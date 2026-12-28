//! Zero-AST pre-parser for lazy function bodies.
//!
//! Validates ECMAScript syntax and static early errors inside eligible function bodies without
//! allocating AST nodes, collecting only the summary metadata ([`LazyFunctionBody`]) required by
//! outer scope analysis and on-demand re-parsing on first call.
//!
//! Any uncommon or syntactically ambiguous construct (such as direct `eval(...)`, `with`, `class`,
//! `super`, `yield`, `await`, `using`, complex destructuring arrow parameters, `CoverInitializedName`,
//! tagged templates, or escaped keywords) cleanly bails out via [`PreParseOutcome::Bailout`] without
//! advancing the caller's cursor, falling back to the full parser with zero semantic divergence.

use crate::{
    Error,
    lexer::{Error as LexError, InputElement, Token, TokenKind},
    parser::{
        Cursor, OrAbrupt,
        expression::{BP_COALESCE, BP_RELATIONAL, infix_binding_power},
    },
    source::UTF8SliceInput,
};
use boa_ast::{
    Keyword, LinearPosition, Position, Punctuator, Spanned,
    expression::operator::binary::{BinaryOp, LogicalOp},
    function::LazyFunctionBody,
};
use boa_interner::{Interner, Sym};
use rustc_hash::FxHashSet;

/// Outcome of attempting to lazily pre-parse a function body.
pub(in crate::parser) enum PreParseOutcome {
    /// Body was validated without building AST nodes.
    Parsed {
        lazy: LazyFunctionBody,
        /// Byte offset immediately after the closing `}` in `full_utf8`.
        end_byte: usize,
        /// Source position immediately after the closing `}`.
        end_pos: Position,
        /// Linear UTF-16 offset immediately after the closing `}`.
        end_linear_pos: LinearPosition,
        /// End position of the closing `}` token (for `FunctionBody::span`).
        close_end_pos: Position,
    },
    /// Encountered an unsupported or ambiguous construct; caller falls back to full parsing.
    Bailout,
    /// Encountered a definite syntax / early error.
    SyntaxError(Error),
}

enum PreParseError {
    Bailout,
    Syntax(Error),
}

impl From<Error> for PreParseError {
    #[inline]
    fn from(err: Error) -> Self {
        Self::Syntax(err)
    }
}

type PResult<T> = Result<T, PreParseError>;

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Default)]
struct ExprInfo {
    /// Simple assignment/update target (identifier or member access).
    assignable: bool,
    /// Unparenthesized identifier symbol (for strict `delete ident` and `eval`/`arguments` checks).
    bare_ident: Option<Sym>,
    /// Parenthesized or unparenthesized `eval` identifier (for conservative direct `eval(` bailout).
    is_eval_ref: bool,
    /// Whether this expression is a unary expression (for `**` LHS restriction `-a ** b`).
    is_unary: bool,
    /// Whether this expression is a simple `[...]` or `{...}` literal that may be an assignment target.
    destructurable: bool,
}

impl ExprInfo {
    const PLAIN: Self = Self {
        assignable: false,
        bare_ident: None,
        is_eval_ref: false,
        is_unary: false,
        destructurable: false,
    };

    const MEMBER: Self = Self {
        assignable: true,
        bare_ident: None,
        is_eval_ref: false,
        is_unary: false,
        destructurable: false,
    };

    #[inline]
    const fn ident(sym: Sym) -> Self {
        Self {
            assignable: true,
            bare_ident: Some(sym),
            is_eval_ref: matches!(sym, Sym::EVAL),
            is_unary: false,
            destructurable: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviousLogical {
    None,
    Logical,
    Coalesce,
}

#[inline]
fn is_strict_reserved_sym(sym: Sym) -> bool {
    sym.is_strict_reserved_identifier()
}

#[inline]
const fn is_eval_or_arguments(sym: Sym) -> bool {
    matches!(sym, Sym::EVAL | Sym::ARGUMENTS)
}

#[inline]
const fn is_assignment_punctuator(p: Punctuator) -> bool {
    matches!(
        p,
        Punctuator::Assign
            | Punctuator::AssignAdd
            | Punctuator::AssignSub
            | Punctuator::AssignMul
            | Punctuator::AssignDiv
            | Punctuator::AssignMod
            | Punctuator::AssignPow
            | Punctuator::AssignLeftSh
            | Punctuator::AssignRightSh
            | Punctuator::AssignURightSh
            | Punctuator::AssignAnd
            | Punctuator::AssignOr
            | Punctuator::AssignXor
            | Punctuator::AssignBoolAnd
            | Punctuator::AssignBoolOr
            | Punctuator::AssignCoalesce
    )
}

#[inline]
fn is_use_strict_directive(sym: Sym, interner: &Interner) -> bool {
    interner
        .resolve(sym)
        .is_some_and(|s| s.utf8() == Some("use strict"))
}

/// Attempts to pre-parse a synchronous function body starting immediately after its opening `{`.
///
/// `param_names` contains the bound parameter names of the enclosing function so they can be
/// excluded from `referenced_idents` (parameters shadow outer bindings of the same name).
#[allow(clippy::too_many_arguments)]
pub(in crate::parser) fn try_preparse_function_body(
    full_utf8: &str,
    start_byte: usize,
    start_pos: Position,
    start_linear_pos: LinearPosition,
    outer_strict: bool,
    param_names: &[Sym],
    interner: &mut Interner,
) -> PreParseOutcome {
    let Some(slice) = full_utf8.get(start_byte..) else {
        return PreParseOutcome::Bailout;
    };

    let mut cursor = Cursor::new_at(
        UTF8SliceInput::from_utf8_str(slice),
        start_pos,
        start_linear_pos,
    );
    cursor.set_strict(outer_strict);
    cursor.set_goal(InputElement::RegExp);

    let mut parser = PreParser {
        cursor,
        interner,
        strict: outer_strict,
        allow_yield: false,
        in_loop: false,
        in_switch: false,
        skip_string_intern: false,
        nested_non_arrow_depth: 0,
        depth: 0,
        contains_this: false,
        contains_new_target: false,
        referenced: FxHashSet::default(),
        lex_stack: Vec::new(),
        var_stack: Vec::new(),
        label_stack: Vec::new(),
    };

    match parser.parse_top_level_body(
        full_utf8,
        start_byte,
        start_pos,
        start_linear_pos,
        param_names,
    ) {
        Ok(outcome) => outcome,
        Err(PreParseError::Bailout) => PreParseOutcome::Bailout,
        Err(PreParseError::Syntax(err)) => PreParseOutcome::SyntaxError(err),
    }
}

/// Maximum recursion depth inside the pre-parser before bailing out to avoid stack overflow on
/// pathological deeply nested inputs.
const MAX_PREPARSE_DEPTH: u16 = 256;

#[allow(clippy::struct_excessive_bools)]
struct PreParser<'src, 'int> {
    cursor: Cursor<UTF8SliceInput<'src>>,
    interner: &'int mut Interner,
    strict: bool,
    allow_yield: bool,
    in_loop: bool,
    in_switch: bool,
    skip_string_intern: bool,
    /// Number of enclosing non-arrow function bodies inside the root pre-parsed function.
    nested_non_arrow_depth: u32,
    depth: u16,
    contains_this: bool,
    contains_new_target: bool,
    referenced: FxHashSet<Sym>,
    /// Flat stack of `(sym, is_function_declaration)` for active lexical scopes.
    lex_stack: Vec<(Sym, bool)>,
    /// Flat stack of `var` (and top-level function) declaration names for active functions.
    var_stack: Vec<Sym>,
    /// Active statement labels `(sym, is_iteration)`.
    label_stack: Vec<(Sym, bool)>,
}

impl PreParser<'_, '_> {
    #[inline]
    fn enter_depth(&mut self) -> PResult<()> {
        if self.depth >= MAX_PREPARSE_DEPTH {
            return Err(PreParseError::Bailout);
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    fn leave_depth(&mut self) {
        self.depth -= 1;
    }

    #[inline]
    fn record_ref(&mut self, sym: Sym) {
        self.referenced.insert(sym);
    }

    /// Returns the non-skipping lookahead index immediately following the first non-line-terminator
    /// token (which is index `2` if a leading `LineTerminator` sits at slot `0`, else `1`).
    #[inline]
    fn skip_past_first(&mut self) -> PResult<usize> {
        if self
            .cursor
            .peek_is_line_terminator(0, self.interner)?
            .unwrap_or(false)
        {
            Ok(2)
        } else {
            Ok(1)
        }
    }

    fn parse_top_level_body(
        &mut self,
        full_utf8: &str,
        start_byte: usize,
        start_pos: Position,
        start_linear_pos: LinearPosition,
        param_names: &[Sym],
    ) -> PResult<PreParseOutcome> {
        let has_use_strict_directive = self.parse_function_statement_list(true)?;

        let close_tok =
            self.cursor
                .expect(Punctuator::CloseBlock, "function body", self.interner)?;
        let close_end_pos = close_tok.span().end();
        let body_linear_pos_end = close_tok.linear_span().start();

        let Some((_, rel_end_byte, end_pos, end_linear_pos)) = self.cursor.utf8_preparse_state()
        else {
            return Err(PreParseError::Bailout);
        };
        let end_byte = start_byte + rel_end_byte;
        let Some(body_byte_end) = end_byte.checked_sub(1) else {
            return Err(PreParseError::Bailout);
        };
        if full_utf8.as_bytes().get(body_byte_end) != Some(&b'}') || body_byte_end < start_byte {
            return Err(PreParseError::Bailout);
        }

        // Remove names declared at this function's own top-level scope (parameters, top-level
        // lexicals, and function-scoped vars) since they shadow outer bindings of the same name.
        for &param in param_names {
            self.referenced.remove(&param);
        }
        for &(sym, _) in &self.lex_stack {
            self.referenced.remove(&sym);
        }
        for &sym in &self.var_stack {
            self.referenced.remove(&sym);
        }

        let top_level_lex_names: Box<[Sym]> = self
            .lex_stack
            .iter()
            .filter_map(|&(sym, is_fn)| (!is_fn).then_some(sym))
            .collect();
        let referenced_idents: Box<[Sym]> = self.referenced.iter().copied().collect();

        let lazy = LazyFunctionBody {
            byte_start: start_byte,
            byte_end: body_byte_end,
            start_pos,
            start_linear_pos,
            body_linear_pos_end,
            linear_pos_end: end_linear_pos,
            strict: has_use_strict_directive,
            contains_direct_eval: false,
            contains_this: self.contains_this,
            contains_super: false,
            contains_new_target: self.contains_new_target,
            top_level_lex_names,
            referenced_idents,
        };

        Ok(PreParseOutcome::Parsed {
            lazy,
            end_byte,
            end_pos,
            end_linear_pos,
            close_end_pos,
        })
    }

    /// Parses statements inside a function body up to `}` (without consuming `}`),
    /// handling directive prologues and top-level lexical/var collision checks.
    ///
    /// Returns `true` if and only if this body's own directive prologue contains `"use strict"`
    /// (matching ECMAScript's `FunctionBodyContainsUseStrict` / Boa's `StatementList::strict()`).
    fn parse_function_statement_list(&mut self, keep_top_stacks: bool) -> PResult<bool> {
        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();
        let mut directive_prologue = true;
        let mut saw_legacy_octal_or_escape = false;
        let mut has_use_strict_directive = false;
        let prev_skip_strings = self.skip_string_intern;
        self.skip_string_intern = false;
        self.cursor.set_skip_string_intern(false);

        let res = (|| -> PResult<bool> {
            loop {
                self.cursor.set_goal(InputElement::RegExp);
                let Some(tok) = self.cursor.peek(0, self.interner)? else {
                    return Err(PreParseError::Syntax(Error::AbruptEnd));
                };
                if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::CloseBlock)) {
                    break;
                }
                if directive_prologue && let TokenKind::StringLiteral((sym, escape)) = *tok.kind() {
                    // Peek ahead to verify this string literal is a standalone directive statement
                    // (`"use strict";` or `"use strict"\n` or `"use strict"}`).
                    // Switch to `Div` so `"str" / 2` is not lexed as a RegExp.
                    self.cursor.set_goal(InputElement::Div);
                    let skip = self.skip_past_first()?;
                    let is_standalone =
                        match self.cursor.peek_no_skip_line_term(skip, self.interner)? {
                            None => true,
                            Some(next) => matches!(
                                next.kind(),
                                TokenKind::Punctuator(
                                    Punctuator::Semicolon | Punctuator::CloseBlock
                                ) | TokenKind::LineTerminator
                            ),
                        };
                    if is_standalone {
                        self.cursor.advance(self.interner);
                        self.cursor
                            .expect_semicolon("directive prologue", self.interner)?;
                        if !escape.is_empty() {
                            saw_legacy_octal_or_escape = true;
                        } else if is_use_strict_directive(sym, self.interner) {
                            has_use_strict_directive = true;
                            if !self.strict {
                                if saw_legacy_octal_or_escape {
                                    return Err(PreParseError::Bailout);
                                }
                                self.strict = true;
                                self.cursor.set_strict(true);
                            }
                        }
                        continue;
                    }
                }
                if directive_prologue {
                    directive_prologue = false;
                    self.skip_string_intern = true;
                    self.cursor.set_skip_string_intern(true);
                }
                self.parse_statement_list_item(lex_mark, true)?;
            }

            // Check top-level lexical names against all function-scoped var names.
            self.check_lex_var_conflict(lex_mark, var_mark, Position::new(1, 1))?;
            Ok(has_use_strict_directive)
        })();

        self.skip_string_intern = prev_skip_strings;
        self.cursor.set_skip_string_intern(prev_skip_strings);
        if !keep_top_stacks {
            self.lex_stack.truncate(lex_mark);
            self.var_stack.truncate(var_mark);
        }
        res
    }

    fn declare_lex(
        &mut self,
        sym: Sym,
        is_fn: bool,
        pos: Position,
        lex_mark: usize,
    ) -> PResult<()> {
        if self.strict && (is_eval_or_arguments(sym) || is_strict_reserved_sym(sym)) {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier in strict mode".into(),
                pos,
            ))));
        }
        for &(existing, existing_is_fn) in &self.lex_stack[lex_mark..] {
            if existing == sym {
                if !self.strict && is_fn && existing_is_fn {
                    return Ok(());
                }
                return Err(PreParseError::Syntax(Error::general(
                    "lexical name declared multiple times",
                    pos,
                )));
            }
        }
        self.lex_stack.push((sym, is_fn));
        Ok(())
    }

    fn declare_var(&mut self, sym: Sym, pos: Position) -> PResult<()> {
        if self.strict && (is_eval_or_arguments(sym) || is_strict_reserved_sym(sym)) {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier in strict mode".into(),
                pos,
            ))));
        }
        self.var_stack.push(sym);
        Ok(())
    }

    fn check_lex_var_conflict(
        &self,
        lex_mark: usize,
        var_mark: usize,
        pos: Position,
    ) -> PResult<()> {
        let lexes = &self.lex_stack[lex_mark..];
        let vars = &self.var_stack[var_mark..];
        if lexes.is_empty() || vars.is_empty() {
            return Ok(());
        }
        if lexes.len() * vars.len() <= 256 {
            for &v in vars {
                if lexes.iter().any(|&(l, _)| l == v) {
                    return Err(PreParseError::Syntax(Error::general(
                        "lexical name declared in var names",
                        pos,
                    )));
                }
            }
        } else {
            let lex_set: FxHashSet<Sym> = lexes.iter().map(|&(l, _)| l).collect();
            for &v in vars {
                if lex_set.contains(&v) {
                    return Err(PreParseError::Syntax(Error::general(
                        "lexical name declared in var names",
                        pos,
                    )));
                }
            }
        }
        Ok(())
    }

    /// Parses a `StatementListItem` inside either a function body (`top_level = true`) or a block/switch.
    fn parse_statement_list_item(&mut self, lex_mark: usize, top_level: bool) -> PResult<()> {
        self.enter_depth()?;
        let res = self.parse_statement_list_item_inner(lex_mark, top_level);
        self.leave_depth();
        res
    }

    fn parse_statement_list_item_inner(&mut self, lex_mark: usize, top_level: bool) -> PResult<()> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *tok.kind() {
            TokenKind::Keyword((Keyword::Function, false)) => {
                self.parse_function_declaration(lex_mark, top_level)
            }
            TokenKind::Keyword((Keyword::Const, false)) => {
                self.parse_lexical_declaration(true, lex_mark, true)
            }
            TokenKind::Keyword((Keyword::Let, false)) => {
                // `let` starts a lexical declaration only when followed by an identifier, `{`, or `[`
                // (or `let`/`yield`/`await` on the same line or `[` regardless of line terminator).
                if self.is_lexical_let_start()? {
                    self.parse_lexical_declaration(false, lex_mark, true)
                } else {
                    self.parse_statement()
                }
            }
            TokenKind::Keyword((Keyword::Async, false)) => {
                self.cursor.set_goal(InputElement::Div);
                let skip = self.skip_past_first()?;
                let is_async_fn = self
                    .cursor
                    .peek_is_line_terminator(skip, self.interner)?
                    .is_some_and(|lt| !lt)
                    && matches!(
                        self.cursor.peek(1, self.interner)?.map(Token::kind),
                        Some(TokenKind::Keyword((Keyword::Function, false)))
                    );
                if is_async_fn {
                    return Err(PreParseError::Bailout);
                }
                self.parse_statement()
            }
            TokenKind::Keyword(
                (Keyword::Class | Keyword::With, _)
                | (Keyword::Function | Keyword::Const | Keyword::Let | Keyword::Async, true),
            ) => Err(PreParseError::Bailout),
            TokenKind::IdentifierName((Sym::USING, _)) => {
                // Could be explicit resource management `using x = ...`; bail out cleanly.
                self.cursor.set_goal(InputElement::Div);
                let skip = self.skip_past_first()?;
                if let Some(next) = self.cursor.peek_no_skip_line_term(skip, self.interner)?
                    && matches!(
                        next.kind(),
                        TokenKind::IdentifierName(_) | TokenKind::Keyword(_)
                    )
                {
                    return Err(PreParseError::Bailout);
                }
                self.parse_statement()
            }
            _ => self.parse_statement(),
        }
    }

    fn is_lexical_let_start(&mut self) -> PResult<bool> {
        self.cursor.set_goal(InputElement::Div);
        let Some(next) = self.cursor.peek(1, self.interner)? else {
            return Ok(false);
        };
        let next_is_bracket = matches!(next.kind(), TokenKind::Punctuator(Punctuator::OpenBracket));
        if next_is_bracket {
            return Ok(true);
        }
        let next_is_binding = matches!(
            next.kind(),
            TokenKind::IdentifierName(_)
                | TokenKind::Punctuator(Punctuator::OpenBlock)
                | TokenKind::Keyword((
                    Keyword::Yield | Keyword::Await | Keyword::Async | Keyword::Of | Keyword::Let,
                    _
                ))
        );
        if !next_is_binding {
            return Ok(false);
        }
        // In non-strict mode, `let\n foo` is ASI expression statement `let; foo`, unless next is `[`.
        if !self.strict {
            let skip = self.skip_past_first()?;
            if self
                .cursor
                .peek_is_line_terminator(skip, self.interner)?
                .unwrap_or(false)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn parse_function_declaration(&mut self, lex_mark: usize, top_level: bool) -> PResult<()> {
        self.cursor.advance(self.interner); // `function`
        let is_generator = matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::Mul))
        );
        if is_generator {
            self.cursor.advance(self.interner); // `*`
        }
        let (name_sym, name_pos) = self.parse_binding_identifier()?;
        if top_level {
            self.declare_var(name_sym, name_pos)?;
        } else {
            self.declare_lex(name_sym, true, name_pos, lex_mark)?;
        }
        self.parse_nested_function_tail(false, is_generator, Some((name_sym, name_pos)))
    }

    /// Parses `(params) { body }` for a nested synchronous (or generator) function declaration or expression.
    fn parse_nested_function_tail(
        &mut self,
        is_expr: bool,
        is_generator: bool,
        fn_name: Option<(Sym, Position)>,
    ) -> PResult<()> {
        let params_pos = self
            .cursor
            .expect(Punctuator::OpenParen, "function", self.interner)?
            .span()
            .end();

        let old_allow_yield = self.allow_yield;
        if is_generator {
            // Generator parameter names may not be `yield`; non-simple generator params bail out
            // cleanly so default initializers containing `yield` are checked by the full parser.
            self.allow_yield = true;
        } else {
            self.allow_yield = false;
        }
        let params_res = self.parse_formal_parameters(Punctuator::CloseParen);
        let (param_names, is_simple, has_duplicates, has_eval_or_args, has_strict_reserved) =
            match params_res {
                Ok(v) => v,
                Err(e) => {
                    self.allow_yield = old_allow_yield;
                    return Err(e);
                }
            };
        if is_generator && !is_simple {
            self.allow_yield = old_allow_yield;
            return Err(PreParseError::Bailout);
        }

        if let Err(e) = self
            .cursor
            .expect(Punctuator::CloseParen, "function", self.interner)
        {
            self.allow_yield = old_allow_yield;
            return Err(e.into());
        }
        if let Err(e) = self
            .cursor
            .expect(Punctuator::OpenBlock, "function", self.interner)
        {
            self.allow_yield = old_allow_yield;
            return Err(e.into());
        }

        let old_strict = self.strict;
        let old_in_loop = self.in_loop;
        let old_in_switch = self.in_switch;
        let label_mark = self.label_stack.len();
        self.in_loop = false;
        self.in_switch = false;
        self.nested_non_arrow_depth += 1;

        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();
        let body_res = self.parse_function_statement_list(true);
        let body_strict = self.strict;

        // Check parameter vs body top-level lexical name collisions before truncating.
        let param_lex_res = if body_res.is_ok() {
            let mut err = Ok(());
            for &(lex_sym, is_fn) in &self.lex_stack[lex_mark..] {
                if !is_fn && param_names.contains(&lex_sym) {
                    err = Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "duplicate parameter and lexical binding".into(),
                        params_pos,
                    ))));
                    break;
                }
            }
            err
        } else {
            Ok(())
        };

        self.lex_stack.truncate(lex_mark);
        self.var_stack.truncate(var_mark);
        self.label_stack.truncate(label_mark);
        self.strict = old_strict;
        self.cursor.set_strict(old_strict);
        self.allow_yield = old_allow_yield;
        self.in_loop = old_in_loop;
        self.in_switch = old_in_switch;
        self.nested_non_arrow_depth -= 1;

        let body_has_use_strict = body_res?;
        param_lex_res?;

        self.cursor
            .expect(Punctuator::CloseBlock, "function", self.interner)?;

        // Validate parameter-strictness early errors now that `body_strict` is known.
        let effective_strict = old_strict || body_strict;
        if effective_strict && has_duplicates {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Duplicate parameter name not allowed in this context".into(),
                params_pos,
            ))));
        }
        if body_has_use_strict && !is_simple {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Illegal 'use strict' directive in function with non-simple parameter list".into(),
                params_pos,
            ))));
        }
        if body_strict && (has_eval_or_args || has_strict_reserved) {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier in strict mode".into(),
                params_pos,
            ))));
        }
        if let Some((sym, pos)) = fn_name
            && effective_strict
            && (is_eval_or_arguments(sym) || is_strict_reserved_sym(sym))
        {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier 'eval' or 'arguments' in strict mode".into(),
                pos,
            ))));
        }
        let _ = is_expr;
        Ok(())
    }

    /// Parses formal parameters until `close_punct`.
    /// Returns `(bound_names, is_simple, has_duplicates, has_eval_or_args, has_strict_reserved)`.
    fn parse_formal_parameters(
        &mut self,
        close_punct: Punctuator,
    ) -> PResult<(Vec<Sym>, bool, bool, bool, bool)> {
        let mut names = Vec::new();
        let mut is_simple = true;
        let mut has_duplicates = false;
        let mut has_eval_or_args = false;
        let mut has_strict_reserved = false;

        self.cursor.set_goal(InputElement::RegExp);
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(p)) if *p == close_punct
        ) {
            return Ok((names, true, false, false, false));
        }

        loop {
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            let param_pos = tok.span().start();
            let is_rest = matches!(tok.kind(), TokenKind::Punctuator(Punctuator::Spread));
            if is_rest {
                is_simple = false;
                self.cursor.advance(self.interner);
            }

            let before = names.len();
            self.parse_binding_pattern_collect(&mut names, &mut is_simple)?;
            for &sym in &names[before..] {
                if is_eval_or_arguments(sym) {
                    has_eval_or_args = true;
                }
                if is_strict_reserved_sym(sym) {
                    has_strict_reserved = true;
                }
            }

            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Assign))
            ) {
                if is_rest {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "Rest parameter may not have a default initializer".into(),
                        param_pos,
                    ))));
                }
                is_simple = false;
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(true)?;
            }

            let next = self.cursor.peek(0, self.interner).or_abrupt()?;
            if matches!(next.kind(), TokenKind::Punctuator(p) if *p == close_punct) {
                break;
            }
            if is_rest {
                return Err(PreParseError::Syntax(Error::unexpected(
                    next.to_string(self.interner),
                    next.span(),
                    "rest parameter must be the last formal parameter",
                )));
            }
            self.cursor
                .expect(Punctuator::Comma, "parameter list", self.interner)?;
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(p)) if *p == close_punct
            ) {
                break;
            }
        }

        // Duplicate detection.
        for i in 0..names.len() {
            if names[..i].contains(&names[i]) {
                has_duplicates = true;
                break;
            }
        }
        if !is_simple && has_duplicates {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Duplicate parameter name not allowed in this context".into(),
                Position::new(1, 1),
            ))));
        }

        Ok((
            names,
            is_simple,
            has_duplicates,
            has_eval_or_args,
            has_strict_reserved,
        ))
    }

    fn parse_binding_identifier(&mut self) -> PResult<(Sym, Position)> {
        let tok = self.cursor.next(self.interner).or_abrupt()?;
        let pos = tok.span().start();
        let sym = match *tok.kind() {
            TokenKind::IdentifierName((sym, escaped)) => {
                if escaped.0 {
                    return Err(PreParseError::Bailout);
                }
                sym
            }
            TokenKind::Keyword((Keyword::Async, false)) => Sym::ASYNC,
            TokenKind::Keyword((Keyword::Of, false)) => Sym::OF,
            TokenKind::Keyword((Keyword::Await, false)) => Sym::AWAIT,
            TokenKind::Keyword((Keyword::Yield, false)) => {
                if self.strict || self.allow_yield {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected 'yield' in strict mode or generator".into(),
                        pos,
                    ))));
                }
                Sym::YIELD
            }
            TokenKind::Keyword((Keyword::Let, false)) => {
                if self.strict {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected 'let' in strict mode".into(),
                        pos,
                    ))));
                }
                Sym::LET
            }
            TokenKind::Keyword((_, true)) => return Err(PreParseError::Bailout),
            _ => {
                return Err(PreParseError::Syntax(Error::expected(
                    ["identifier".to_owned()],
                    tok.to_string(self.interner),
                    tok.span(),
                    "binding identifier",
                )));
            }
        };
        if self.strict && (is_eval_or_arguments(sym) || is_strict_reserved_sym(sym)) {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier in strict mode".into(),
                pos,
            ))));
        }
        Ok((sym, pos))
    }

    fn parse_binding_pattern_collect(
        &mut self,
        out: &mut Vec<Sym>,
        is_simple: &mut bool,
    ) -> PResult<()> {
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *tok.kind() {
            TokenKind::Punctuator(Punctuator::OpenBlock) => {
                *is_simple = false;
                self.cursor.advance(self.interner);
                self.parse_object_binding_pattern(out)
            }
            TokenKind::Punctuator(Punctuator::OpenBracket) => {
                *is_simple = false;
                self.cursor.advance(self.interner);
                self.parse_array_binding_pattern(out)
            }
            _ => {
                let (sym, _) = self.parse_binding_identifier()?;
                out.push(sym);
                Ok(())
            }
        }
    }

    fn parse_object_binding_pattern(&mut self, out: &mut Vec<Sym>) -> PResult<()> {
        self.enter_depth()?;
        let res = self.parse_object_binding_pattern_inner(out);
        self.leave_depth();
        res
    }

    fn parse_object_binding_pattern_inner(&mut self, out: &mut Vec<Sym>) -> PResult<()> {
        let mut dummy = false;
        loop {
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::CloseBlock)) {
                self.cursor.advance(self.interner);
                return Ok(());
            }
            if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::Spread)) {
                self.cursor.advance(self.interner);
                let (sym, _) = self.parse_binding_identifier()?;
                out.push(sym);
                self.cursor.expect(
                    Punctuator::CloseBlock,
                    "object binding pattern",
                    self.interner,
                )?;
                return Ok(());
            }

            // PropertyName: BindingElement  OR  SingleNameBinding
            let is_computed = matches!(tok.kind(), TokenKind::Punctuator(Punctuator::OpenBracket));
            let is_literal_key = matches!(
                tok.kind(),
                TokenKind::StringLiteral(_) | TokenKind::NumericLiteral(_)
            );
            if is_computed {
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(true)?;
                self.cursor
                    .expect(Punctuator::CloseBracket, "computed property", self.interner)?;
                self.cursor
                    .expect(Punctuator::Colon, "object binding pattern", self.interner)?;
                self.parse_binding_pattern_collect(out, &mut dummy)?;
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Assign))
                ) {
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(true)?;
                }
            } else if is_literal_key {
                self.cursor.advance(self.interner);
                self.cursor
                    .expect(Punctuator::Colon, "object binding pattern", self.interner)?;
                self.parse_binding_pattern_collect(out, &mut dummy)?;
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Assign))
                ) {
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(true)?;
                }
            } else {
                // Identifier or keyword key: check if followed by `:`
                let next_is_colon = matches!(
                    self.cursor.peek(1, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Colon))
                );
                if next_is_colon {
                    self.consume_property_name_word()?;
                    self.cursor.advance(self.interner); // `:`
                    self.parse_binding_pattern_collect(out, &mut dummy)?;
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Assign))
                    ) {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(true)?;
                    }
                } else {
                    let (sym, _) = self.parse_binding_identifier()?;
                    out.push(sym);
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Assign))
                    ) {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(true)?;
                    }
                }
            }

            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Comma))
            ) {
                self.cursor.advance(self.interner);
            } else {
                self.cursor.expect(
                    Punctuator::CloseBlock,
                    "object binding pattern",
                    self.interner,
                )?;
                return Ok(());
            }
        }
    }

    fn parse_array_binding_pattern(&mut self, out: &mut Vec<Sym>) -> PResult<()> {
        self.enter_depth()?;
        let res = self.parse_array_binding_pattern_inner(out);
        self.leave_depth();
        res
    }

    fn parse_array_binding_pattern_inner(&mut self, out: &mut Vec<Sym>) -> PResult<()> {
        let mut dummy = false;
        loop {
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::CloseBracket) => {
                    self.cursor.advance(self.interner);
                    return Ok(());
                }
                TokenKind::Punctuator(Punctuator::Comma) => {
                    self.cursor.advance(self.interner);
                }
                TokenKind::Punctuator(Punctuator::Spread) => {
                    self.cursor.advance(self.interner);
                    self.parse_binding_pattern_collect(out, &mut dummy)?;
                    self.cursor.expect(
                        Punctuator::CloseBracket,
                        "array binding pattern",
                        self.interner,
                    )?;
                    return Ok(());
                }
                _ => {
                    self.parse_binding_pattern_collect(out, &mut dummy)?;
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Assign))
                    ) {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(true)?;
                    }
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Comma))
                    ) {
                        self.cursor.advance(self.interner);
                    } else {
                        self.cursor.expect(
                            Punctuator::CloseBracket,
                            "array binding pattern",
                            self.interner,
                        )?;
                        return Ok(());
                    }
                }
            }
        }
    }

    fn consume_property_name_word(&mut self) -> PResult<()> {
        let tok = self.cursor.next(self.interner).or_abrupt()?;
        match tok.kind() {
            TokenKind::IdentifierName(_)
            | TokenKind::Keyword(_)
            | TokenKind::BooleanLiteral(_)
            | TokenKind::NullLiteral(_) => Ok(()),
            _ => Err(PreParseError::Syntax(Error::expected(
                ["property name".to_owned()],
                tok.to_string(self.interner),
                tok.span(),
                "property name",
            ))),
        }
    }

    fn parse_lexical_declaration(
        &mut self,
        is_const: bool,
        lex_mark: usize,
        allow_in: bool,
    ) -> PResult<()> {
        let start_pos = self.cursor.next(self.interner).or_abrupt()?.span().start();
        let mut names = Vec::new();
        let mut dummy = false;
        loop {
            let pat_start = names.len();
            let is_destructuring = matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(
                    Punctuator::OpenBlock | Punctuator::OpenBracket
                ))
            );
            self.parse_binding_pattern_collect(&mut names, &mut dummy)?;
            for &sym in &names[pat_start..] {
                if sym == Sym::LET {
                    return Err(PreParseError::Syntax(Error::general(
                        "Cannot use 'let' as a lexically bound name",
                        start_pos,
                    )));
                }
                self.declare_lex(sym, false, start_pos, lex_mark)?;
            }
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Assign))
            ) {
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(allow_in)?;
            } else if is_const || is_destructuring {
                return Err(PreParseError::Syntax(Error::general(
                    "Missing initializer in destructuring or const declaration",
                    start_pos,
                )));
            }
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Comma))
            ) {
                self.cursor.advance(self.interner);
            } else {
                break;
            }
        }
        self.cursor
            .expect_semicolon("lexical declaration", self.interner)?;
        Ok(())
    }

    fn parse_var_statement(&mut self) -> PResult<()> {
        let start_pos = self.cursor.next(self.interner).or_abrupt()?.span().start();
        self.parse_var_declaration_list(true, start_pos)?;
        self.cursor
            .expect_semicolon("variable statement", self.interner)?;
        Ok(())
    }

    fn parse_var_declaration_list(&mut self, allow_in: bool, start_pos: Position) -> PResult<()> {
        let mut names = Vec::new();
        let mut dummy = false;
        loop {
            let pat_start = names.len();
            let is_destructuring = matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(
                    Punctuator::OpenBlock | Punctuator::OpenBracket
                ))
            );
            self.parse_binding_pattern_collect(&mut names, &mut dummy)?;
            for &sym in &names[pat_start..] {
                self.declare_var(sym, start_pos)?;
            }
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Assign))
            ) {
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(allow_in)?;
            } else if is_destructuring {
                return Err(PreParseError::Syntax(Error::general(
                    "Missing initializer in destructuring declaration",
                    start_pos,
                )));
            }
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Comma))
            ) {
                self.cursor.advance(self.interner);
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_statement(&mut self) -> PResult<()> {
        self.enter_depth()?;
        let res = self.parse_statement_inner(false);
        self.leave_depth();
        res
    }

    /// `allow_labelled_iter`: `true` immediately after a label so iteration statements know their
    /// label permits `continue label`.
    fn parse_statement_inner(&mut self, is_labelled: bool) -> PResult<()> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        let tok_span = tok.span();
        let is_let_kw = matches!(tok.kind(), TokenKind::Keyword((Keyword::Let, false)));
        let is_label_cand = matches!(
            tok.kind(),
            TokenKind::IdentifierName(_)
                | TokenKind::Keyword((
                    Keyword::Async | Keyword::Await | Keyword::Yield | Keyword::Of | Keyword::Let,
                    false
                ))
        );
        match *tok.kind() {
            TokenKind::Punctuator(Punctuator::OpenBlock) => self.parse_block(),
            TokenKind::Punctuator(Punctuator::Semicolon) => {
                self.cursor.advance(self.interner);
                Ok(())
            }
            TokenKind::Keyword((Keyword::Var, false)) => self.parse_var_statement(),
            TokenKind::Keyword((Keyword::If, false)) => self.parse_if_statement(),
            TokenKind::Keyword((Keyword::While, false)) => self.parse_while_statement(),
            TokenKind::Keyword((Keyword::Do, false)) => self.parse_do_while_statement(),
            TokenKind::Keyword((Keyword::For, false)) => self.parse_for_statement(),
            TokenKind::Keyword((Keyword::Switch, false)) => self.parse_switch_statement(),
            TokenKind::Keyword((Keyword::Try, false)) => self.parse_try_statement(),
            TokenKind::Keyword((Keyword::Return, false)) => self.parse_return_statement(),
            TokenKind::Keyword((Keyword::Throw, false)) => self.parse_throw_statement(),
            TokenKind::Keyword((Keyword::Break, false)) => self.parse_break_statement(),
            TokenKind::Keyword((Keyword::Continue, false)) => self.parse_continue_statement(),
            TokenKind::Keyword((Keyword::Debugger, false)) => {
                self.cursor.advance(self.interner);
                self.cursor
                    .expect_semicolon("debugger statement", self.interner)?;
                Ok(())
            }
            TokenKind::Keyword((Keyword::With | Keyword::Class | Keyword::Function, _)) => {
                // `function` in statement position can be Annex B (e.g. `if (x) function f() {}`),
                // or a syntax error in strict/other positions; bail out to let the full parser handle it.
                Err(PreParseError::Bailout)
            }
            TokenKind::Keyword((Keyword::Const, false)) => Err(PreParseError::Syntax(
                Error::unexpected("const", tok_span, "statement"),
            )),
            _ => {
                if is_let_kw && self.is_lexical_let_start()? {
                    return Err(PreParseError::Syntax(Error::unexpected(
                        "let",
                        tok_span,
                        "statement",
                    )));
                }
                if is_label_cand {
                    self.cursor.set_goal(InputElement::Div);
                    if matches!(
                        self.cursor.peek(1, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Colon))
                    ) {
                        return self.parse_labelled_statement();
                    }
                }
                let _ = is_labelled;
                self.parse_expression(true)?;
                self.cursor
                    .expect_semicolon("expression statement", self.interner)?;
                Ok(())
            }
        }
    }

    fn parse_block(&mut self) -> PResult<()> {
        let pos = self
            .cursor
            .expect(Punctuator::OpenBlock, "block", self.interner)?
            .span()
            .start();
        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();

        loop {
            self.cursor.set_goal(InputElement::RegExp);
            let Some(tok) = self.cursor.peek(0, self.interner)? else {
                return Err(PreParseError::Syntax(Error::AbruptEnd));
            };
            if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::CloseBlock)) {
                self.cursor.advance(self.interner);
                break;
            }
            self.parse_statement_list_item(lex_mark, false)?;
        }

        let res = self.check_lex_var_conflict(lex_mark, var_mark, pos);
        self.lex_stack.truncate(lex_mark);
        res
    }

    fn parse_if_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `if`
        self.cursor
            .expect(Punctuator::OpenParen, "if statement", self.interner)?;
        self.parse_expression(true)?;
        self.cursor
            .expect(Punctuator::CloseParen, "if statement", self.interner)?;
        self.parse_statement()?;
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Keyword((Keyword::Else, false)))
        ) {
            self.cursor.advance(self.interner);
            self.parse_statement()?;
        }
        Ok(())
    }

    fn parse_while_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `while`
        self.cursor
            .expect(Punctuator::OpenParen, "while statement", self.interner)?;
        self.parse_expression(true)?;
        self.cursor
            .expect(Punctuator::CloseParen, "while statement", self.interner)?;
        let old = self.in_loop;
        self.in_loop = true;
        let res = self.parse_statement();
        self.in_loop = old;
        res
    }

    fn parse_do_while_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `do`
        let old = self.in_loop;
        self.in_loop = true;
        let res = self.parse_statement();
        self.in_loop = old;
        res?;
        self.cursor
            .expect((Keyword::While, false), "do-while statement", self.interner)?;
        self.cursor
            .expect(Punctuator::OpenParen, "do-while statement", self.interner)?;
        self.parse_expression(true)?;
        self.cursor
            .expect(Punctuator::CloseParen, "do-while statement", self.interner)?;
        // ES6+: optional semicolon after `do ... while (...)` even without line terminator.
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::Semicolon))
        ) {
            self.cursor.advance(self.interner);
        }
        Ok(())
    }

    fn parse_for_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `for`
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Keyword((Keyword::Await, _)))
        ) {
            return Err(PreParseError::Bailout);
        }
        let open_pos = self
            .cursor
            .expect(Punctuator::OpenParen, "for statement", self.interner)?
            .span()
            .start();

        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();
        let mut has_lex_init = false;

        self.cursor.set_goal(InputElement::RegExp);
        let first = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *first.kind() {
            TokenKind::Punctuator(Punctuator::Semicolon) => {
                self.cursor.advance(self.interner);
                self.parse_for_c_style_tail()?;
            }
            TokenKind::Keyword((Keyword::Var, false)) => {
                self.cursor.advance(self.interner);
                let mut names = Vec::new();
                let mut dummy = false;
                let is_destructuring = matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(
                        Punctuator::OpenBlock | Punctuator::OpenBracket
                    ))
                );
                self.parse_binding_pattern_collect(&mut names, &mut dummy)?;
                for &sym in &names {
                    self.declare_var(sym, open_pos)?;
                }
                let next_kind = self.cursor.peek(0, self.interner).or_abrupt()?.kind();
                match next_kind {
                    TokenKind::Keyword((Keyword::In, false)) => {
                        self.cursor.advance(self.interner);
                        self.parse_expression(true)?;
                        self.cursor.expect(
                            Punctuator::CloseParen,
                            "for-in statement",
                            self.interner,
                        )?;
                    }
                    TokenKind::Keyword((Keyword::Of, false)) => {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(true)?;
                        self.cursor.expect(
                            Punctuator::CloseParen,
                            "for-of statement",
                            self.interner,
                        )?;
                    }
                    TokenKind::Keyword((Keyword::In | Keyword::Of, true)) => {
                        return Err(PreParseError::Bailout);
                    }
                    _ => {
                        if matches!(next_kind, TokenKind::Punctuator(Punctuator::Assign)) {
                            self.cursor.advance(self.interner);
                            self.parse_assignment_expression(false)?;
                            // Non-strict Annex B `for (var x = 1 in obj)` — bail out cleanly.
                            if matches!(
                                self.cursor.peek(0, self.interner)?.map(Token::kind),
                                Some(TokenKind::Keyword((Keyword::In, _)))
                            ) {
                                return Err(PreParseError::Bailout);
                            }
                        } else if is_destructuring {
                            return Err(PreParseError::Syntax(Error::general(
                                "Missing initializer in destructuring declaration",
                                open_pos,
                            )));
                        }
                        if matches!(
                            self.cursor.peek(0, self.interner)?.map(Token::kind),
                            Some(TokenKind::Punctuator(Punctuator::Comma))
                        ) {
                            self.cursor.advance(self.interner);
                            self.parse_var_declaration_list(false, open_pos)?;
                        }
                        self.cursor.expect(
                            Punctuator::Semicolon,
                            "for statement",
                            self.interner,
                        )?;
                        self.parse_for_c_style_tail()?;
                    }
                }
            }
            TokenKind::Keyword((Keyword::Const, false)) => {
                has_lex_init = true;
                self.parse_for_lex_head(true, lex_mark, open_pos)?;
            }
            TokenKind::Keyword((Keyword::Let, false)) => {
                if matches!(
                    self.cursor.peek(1, self.interner)?.map(Token::kind),
                    Some(TokenKind::Keyword((Keyword::In, _)))
                ) {
                    return Err(PreParseError::Bailout);
                }
                if self.is_lexical_let_start()? {
                    has_lex_init = true;
                    self.parse_for_lex_head(false, lex_mark, open_pos)?;
                } else {
                    return Err(PreParseError::Bailout);
                }
            }
            _ => {
                let expr = self.parse_expression(false)?;
                let next_kind = self.cursor.peek(0, self.interner).or_abrupt()?.kind();
                match next_kind {
                    TokenKind::Keyword((Keyword::In, false)) => {
                        if !expr.assignable && !expr.destructurable {
                            return Err(PreParseError::Bailout);
                        }
                        if self.strict && expr.bare_ident.is_some_and(is_eval_or_arguments) {
                            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                                "invalid left-hand side in for-in".into(),
                                open_pos,
                            ))));
                        }
                        self.cursor.advance(self.interner);
                        self.parse_expression(true)?;
                        self.cursor.expect(
                            Punctuator::CloseParen,
                            "for-in statement",
                            self.interner,
                        )?;
                    }
                    TokenKind::Keyword((Keyword::Of, false)) => {
                        if !expr.assignable && !expr.destructurable {
                            return Err(PreParseError::Bailout);
                        }
                        if self.strict && expr.bare_ident.is_some_and(is_eval_or_arguments) {
                            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                                "invalid left-hand side in for-of".into(),
                                open_pos,
                            ))));
                        }
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(true)?;
                        self.cursor.expect(
                            Punctuator::CloseParen,
                            "for-of statement",
                            self.interner,
                        )?;
                    }
                    TokenKind::Keyword((Keyword::In | Keyword::Of, true)) => {
                        return Err(PreParseError::Bailout);
                    }
                    _ => {
                        self.cursor.expect(
                            Punctuator::Semicolon,
                            "for statement",
                            self.interner,
                        )?;
                        self.parse_for_c_style_tail()?;
                    }
                }
            }
        }

        let old = self.in_loop;
        self.in_loop = true;
        let body_res = self.parse_statement();
        self.in_loop = old;

        let conflict_res = if body_res.is_ok() && has_lex_init {
            self.check_lex_var_conflict(lex_mark, var_mark, open_pos)
        } else {
            Ok(())
        };
        if has_lex_init {
            self.lex_stack.truncate(lex_mark);
        }
        body_res?;
        conflict_res
    }

    fn parse_for_lex_head(
        &mut self,
        is_const: bool,
        lex_mark: usize,
        start_pos: Position,
    ) -> PResult<()> {
        self.cursor.advance(self.interner); // `let` or `const`
        let mut names = Vec::new();
        let mut dummy = false;
        let is_destructuring = matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(
                Punctuator::OpenBlock | Punctuator::OpenBracket
            ))
        );
        self.parse_binding_pattern_collect(&mut names, &mut dummy)?;
        for &sym in &names {
            if sym == Sym::LET {
                return Err(PreParseError::Syntax(Error::general(
                    "Cannot use 'let' as a lexically bound name",
                    start_pos,
                )));
            }
            self.declare_lex(sym, false, start_pos, lex_mark)?;
        }

        let next_kind = self.cursor.peek(0, self.interner).or_abrupt()?.kind();
        match next_kind {
            TokenKind::Keyword((Keyword::In, false)) => {
                self.cursor.advance(self.interner);
                self.parse_expression(true)?;
                self.cursor
                    .expect(Punctuator::CloseParen, "for-in statement", self.interner)?;
                Ok(())
            }
            TokenKind::Keyword((Keyword::Of, false)) => {
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(true)?;
                self.cursor
                    .expect(Punctuator::CloseParen, "for-of statement", self.interner)?;
                Ok(())
            }
            TokenKind::Keyword((Keyword::In | Keyword::Of, true)) => Err(PreParseError::Bailout),
            _ => {
                if matches!(next_kind, TokenKind::Punctuator(Punctuator::Assign)) {
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(false)?;
                } else if is_const || is_destructuring {
                    return Err(PreParseError::Syntax(Error::general(
                        "Expected initializer for const or destructuring declaration",
                        start_pos,
                    )));
                }
                while matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Comma))
                ) {
                    self.cursor.advance(self.interner);
                    let pat_start = names.len();
                    let is_dest = matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(
                            Punctuator::OpenBlock | Punctuator::OpenBracket
                        ))
                    );
                    self.parse_binding_pattern_collect(&mut names, &mut dummy)?;
                    for &sym in &names[pat_start..] {
                        if sym == Sym::LET {
                            return Err(PreParseError::Syntax(Error::general(
                                "Cannot use 'let' as a lexically bound name",
                                start_pos,
                            )));
                        }
                        self.declare_lex(sym, false, start_pos, lex_mark)?;
                    }
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Assign))
                    ) {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(false)?;
                    } else if is_const || is_dest {
                        return Err(PreParseError::Syntax(Error::general(
                            "Expected initializer for const or destructuring declaration",
                            start_pos,
                        )));
                    }
                }
                self.cursor
                    .expect(Punctuator::Semicolon, "for statement", self.interner)?;
                self.parse_for_c_style_tail()
            }
        }
    }

    fn parse_for_c_style_tail(&mut self) -> PResult<()> {
        if !matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::Semicolon))
        ) {
            self.parse_expression(true)?;
        }
        self.cursor
            .expect(Punctuator::Semicolon, "for statement", self.interner)?;
        if !matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::CloseParen))
        ) {
            self.parse_expression(true)?;
        }
        self.cursor
            .expect(Punctuator::CloseParen, "for statement", self.interner)?;
        Ok(())
    }

    fn parse_switch_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `switch`
        self.cursor
            .expect(Punctuator::OpenParen, "switch statement", self.interner)?;
        self.parse_expression(true)?;
        self.cursor
            .expect(Punctuator::CloseParen, "switch statement", self.interner)?;
        let pos = self
            .cursor
            .expect(Punctuator::OpenBlock, "switch statement", self.interner)?
            .span()
            .start();

        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();
        let old_switch = self.in_switch;
        self.in_switch = true;
        let mut saw_default = false;

        let res = (|| -> PResult<()> {
            loop {
                self.cursor.set_goal(InputElement::RegExp);
                let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
                match *tok.kind() {
                    TokenKind::Punctuator(Punctuator::CloseBlock) => {
                        self.cursor.advance(self.interner);
                        break;
                    }
                    TokenKind::Keyword((Keyword::Case, false)) => {
                        self.cursor.advance(self.interner);
                        self.parse_expression(true)?;
                        self.cursor
                            .expect(Punctuator::Colon, "switch case", self.interner)?;
                    }
                    TokenKind::Keyword((Keyword::Default, false)) => {
                        if saw_default {
                            return Err(PreParseError::Syntax(Error::general(
                                "More than one default clause in switch statement",
                                tok.span().start(),
                            )));
                        }
                        saw_default = true;
                        self.cursor.advance(self.interner);
                        self.cursor
                            .expect(Punctuator::Colon, "switch default", self.interner)?;
                    }
                    _ => {
                        return Err(PreParseError::Syntax(Error::expected(
                            ["case".to_owned(), "default".to_owned(), "}".to_owned()],
                            tok.to_string(self.interner),
                            tok.span(),
                            "switch statement",
                        )));
                    }
                }

                // Parse case clause statements until next case/default/}.
                loop {
                    self.cursor.set_goal(InputElement::RegExp);
                    let Some(t) = self.cursor.peek(0, self.interner)? else {
                        return Err(PreParseError::Syntax(Error::AbruptEnd));
                    };
                    if matches!(
                        t.kind(),
                        TokenKind::Punctuator(Punctuator::CloseBlock)
                            | TokenKind::Keyword((Keyword::Case | Keyword::Default, false))
                    ) {
                        break;
                    }
                    self.parse_statement_list_item(lex_mark, false)?;
                }
            }
            Ok(())
        })();

        self.in_switch = old_switch;
        let conflict = if res.is_ok() {
            self.check_lex_var_conflict(lex_mark, var_mark, pos)
        } else {
            Ok(())
        };
        self.lex_stack.truncate(lex_mark);
        res?;
        conflict
    }

    fn parse_try_statement(&mut self) -> PResult<()> {
        let pos = self.cursor.next(self.interner).or_abrupt()?.span().start(); // `try`
        self.parse_block()?;

        let mut has_handler = false;
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Keyword((Keyword::Catch, false)))
        ) {
            has_handler = true;
            self.cursor.advance(self.interner);
            let mut catch_names = Vec::new();
            let mut is_simple_catch = true;
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::OpenParen))
            ) {
                self.cursor.advance(self.interner);
                self.parse_binding_pattern_collect(&mut catch_names, &mut is_simple_catch)?;
                // Duplicate catch parameter names are always a syntax error.
                for i in 0..catch_names.len() {
                    if catch_names[..i].contains(&catch_names[i]) {
                        return Err(PreParseError::Syntax(Error::general(
                            "duplicate catch parameter",
                            pos,
                        )));
                    }
                }
                self.cursor
                    .expect(Punctuator::CloseParen, "catch clause", self.interner)?;
            }
            let catch_pos = self
                .cursor
                .expect(Punctuator::OpenBlock, "catch block", self.interner)?
                .span()
                .start();
            let lex_mark = self.lex_stack.len();
            let var_mark = self.var_stack.len();

            loop {
                self.cursor.set_goal(InputElement::RegExp);
                let Some(tok) = self.cursor.peek(0, self.interner)? else {
                    return Err(PreParseError::Syntax(Error::AbruptEnd));
                };
                if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::CloseBlock)) {
                    self.cursor.advance(self.interner);
                    break;
                }
                self.parse_statement_list_item(lex_mark, false)?;
            }

            let mut err = self.check_lex_var_conflict(lex_mark, var_mark, catch_pos);
            if err.is_ok() && !catch_names.is_empty() {
                for &(l, _) in &self.lex_stack[lex_mark..] {
                    if catch_names.contains(&l) {
                        err = Err(PreParseError::Syntax(Error::general(
                            "catch parameter identifier declared in catch body",
                            catch_pos,
                        )));
                        break;
                    }
                }
                if err.is_ok() && !is_simple_catch {
                    for &v in &self.var_stack[var_mark..] {
                        if catch_names.contains(&v) {
                            err = Err(PreParseError::Syntax(Error::general(
                                "catch parameter identifier declared in catch body",
                                catch_pos,
                            )));
                            break;
                        }
                    }
                }
            }
            self.lex_stack.truncate(lex_mark);
            err?;
        }

        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Keyword((Keyword::Finally, false)))
        ) {
            has_handler = true;
            self.cursor.advance(self.interner);
            self.parse_block()?;
        }

        if !has_handler {
            return Err(PreParseError::Syntax(Error::general(
                "Missing catch or finally after try",
                pos,
            )));
        }
        Ok(())
    }

    fn parse_return_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `return`
        self.cursor.set_goal(InputElement::RegExp);
        if let Some(tok) = self.cursor.peek_no_skip_line_term(0, self.interner)? {
            match tok.kind() {
                TokenKind::Punctuator(Punctuator::Semicolon) => {
                    self.cursor.advance(self.interner);
                    return Ok(());
                }
                TokenKind::LineTerminator | TokenKind::Punctuator(Punctuator::CloseBlock) => {
                    return Ok(());
                }
                _ => {}
            }
            self.parse_expression(true)?;
            self.cursor
                .expect_semicolon("return statement", self.interner)?;
        }
        Ok(())
    }

    fn parse_throw_statement(&mut self) -> PResult<()> {
        self.cursor.advance(self.interner); // `throw`
        self.cursor.set_goal(InputElement::RegExp);
        self.cursor
            .peek_expect_no_lineterminator(0, "throw statement", self.interner)?;
        self.parse_expression(true)?;
        self.cursor
            .expect_semicolon("throw statement", self.interner)?;
        Ok(())
    }

    fn parse_break_statement(&mut self) -> PResult<()> {
        let pos = self.cursor.next(self.interner).or_abrupt()?.span().start();
        if let Some(tok) = self.cursor.peek_no_skip_line_term(0, self.interner)? {
            match tok.kind() {
                TokenKind::Punctuator(Punctuator::Semicolon) => {
                    self.cursor.advance(self.interner);
                    if !self.in_loop && !self.in_switch {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "Illegal break statement".into(),
                            pos,
                        ))));
                    }
                    return Ok(());
                }
                TokenKind::LineTerminator | TokenKind::Punctuator(Punctuator::CloseBlock) => {
                    if !self.in_loop && !self.in_switch {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "Illegal break statement".into(),
                            pos,
                        ))));
                    }
                    return Ok(());
                }
                _ => {
                    let (label, label_pos) = self.parse_label_identifier()?;
                    if !self.label_stack.iter().any(|&(l, _)| l == label) {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "undefined break target".into(),
                            label_pos,
                        ))));
                    }
                    self.cursor
                        .expect_semicolon("break statement", self.interner)?;
                    return Ok(());
                }
            }
        }
        if !self.in_loop && !self.in_switch {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Illegal break statement".into(),
                pos,
            ))));
        }
        Ok(())
    }

    fn parse_continue_statement(&mut self) -> PResult<()> {
        let pos = self.cursor.next(self.interner).or_abrupt()?.span().start();
        if let Some(tok) = self.cursor.peek_no_skip_line_term(0, self.interner)? {
            match tok.kind() {
                TokenKind::Punctuator(Punctuator::Semicolon) => {
                    self.cursor.advance(self.interner);
                    if !self.in_loop {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "Illegal continue statement".into(),
                            pos,
                        ))));
                    }
                    return Ok(());
                }
                TokenKind::LineTerminator | TokenKind::Punctuator(Punctuator::CloseBlock) => {
                    if !self.in_loop {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "Illegal continue statement".into(),
                            pos,
                        ))));
                    }
                    return Ok(());
                }
                _ => {
                    let (label, label_pos) = self.parse_label_identifier()?;
                    if !self
                        .label_stack
                        .iter()
                        .any(|&(l, is_iter)| l == label && is_iter)
                    {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "undefined continue target".into(),
                            label_pos,
                        ))));
                    }
                    self.cursor
                        .expect_semicolon("continue statement", self.interner)?;
                    return Ok(());
                }
            }
        }
        if !self.in_loop {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Illegal continue statement".into(),
                pos,
            ))));
        }
        Ok(())
    }

    fn parse_label_identifier(&mut self) -> PResult<(Sym, Position)> {
        let tok = self.cursor.next(self.interner).or_abrupt()?;
        let pos = tok.span().start();
        let sym = match *tok.kind() {
            TokenKind::IdentifierName((sym, escaped)) => {
                if escaped.0 {
                    return Err(PreParseError::Bailout);
                }
                if self.strict && is_strict_reserved_sym(sym) {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected strict mode reserved word".into(),
                        pos,
                    ))));
                }
                sym
            }
            TokenKind::Keyword((Keyword::Async, false)) => Sym::ASYNC,
            TokenKind::Keyword((Keyword::Of, false)) => Sym::OF,
            TokenKind::Keyword((Keyword::Await, false)) => Sym::AWAIT,
            TokenKind::Keyword((Keyword::Yield, false)) if !self.strict && !self.allow_yield => {
                Sym::YIELD
            }
            TokenKind::Keyword((Keyword::Let, false)) if !self.strict => Sym::LET,
            _ => {
                return Err(PreParseError::Syntax(Error::expected(
                    ["label identifier".to_owned()],
                    tok.to_string(self.interner),
                    tok.span(),
                    "label",
                )));
            }
        };
        Ok((sym, pos))
    }

    fn parse_labelled_statement(&mut self) -> PResult<()> {
        let label_mark = self.label_stack.len();
        // Collect consecutive labels `a: b: for (...)` so all of them share iteration-target status.
        loop {
            let (sym, pos) = self.parse_label_identifier()?;
            self.cursor
                .expect(Punctuator::Colon, "labelled statement", self.interner)?;
            if self.label_stack.iter().any(|&(l, _)| l == sym) {
                self.label_stack.truncate(label_mark);
                return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                    "duplicate label".into(),
                    pos,
                ))));
            }
            self.label_stack.push((sym, false));

            self.cursor.set_goal(InputElement::RegExp);
            let is_next_label_cand = matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(
                    TokenKind::IdentifierName(_)
                        | TokenKind::Keyword((
                            Keyword::Async
                                | Keyword::Await
                                | Keyword::Yield
                                | Keyword::Of
                                | Keyword::Let,
                            false
                        ))
                )
            );
            let is_next_label = if is_next_label_cand {
                self.cursor.set_goal(InputElement::Div);
                matches!(
                    self.cursor.peek(1, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Colon))
                )
            } else {
                false
            };
            if !is_next_label {
                break;
            }
        }

        let is_iter = matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Keyword((
                Keyword::For | Keyword::While | Keyword::Do,
                false
            )))
        );
        if is_iter {
            for entry in &mut self.label_stack[label_mark..] {
                entry.1 = true;
            }
        }
        let res = self.parse_statement_inner(true);
        self.label_stack.truncate(label_mark);
        res
    }

    // ---- Expressions ----

    fn parse_expression(&mut self, allow_in: bool) -> PResult<ExprInfo> {
        let mut info = self.parse_assignment_expression(allow_in)?;
        while matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::Comma))
        ) {
            self.cursor.advance(self.interner);
            self.parse_assignment_expression(allow_in)?;
            info = ExprInfo::PLAIN;
        }
        Ok(info)
    }

    fn parse_assignment_expression(&mut self, allow_in: bool) -> PResult<ExprInfo> {
        self.enter_depth()?;
        let res = self.parse_assignment_expression_inner(allow_in);
        self.leave_depth();
        res
    }

    fn parse_assignment_expression_inner(&mut self, allow_in: bool) -> PResult<ExprInfo> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        let tok_start = tok.span().start();
        let tok_linear_start = tok.linear_span().start();
        if self.allow_yield && matches!(tok.kind(), TokenKind::Keyword((Keyword::Yield, false))) {
            self.cursor.advance(self.interner); // `yield`
            self.cursor.set_goal(InputElement::RegExp);
            if let Some(next) = self.cursor.peek_no_skip_line_term(0, self.interner)? {
                match next.kind() {
                    TokenKind::LineTerminator
                    | TokenKind::Punctuator(
                        Punctuator::Semicolon
                        | Punctuator::CloseBlock
                        | Punctuator::CloseParen
                        | Punctuator::CloseBracket
                        | Punctuator::Comma
                        | Punctuator::Colon,
                    ) => return Ok(ExprInfo::PLAIN),
                    TokenKind::Punctuator(Punctuator::Mul) => {
                        self.cursor.advance(self.interner);
                        self.parse_assignment_expression(allow_in)?;
                        return Ok(ExprInfo::PLAIN);
                    }
                    _ => {
                        self.parse_assignment_expression(allow_in)?;
                        return Ok(ExprInfo::PLAIN);
                    }
                }
            }
            return Ok(ExprInfo::PLAIN);
        }
        let is_async_kw = matches!(tok.kind(), TokenKind::Keyword((Keyword::Async, false)));
        let is_ident_arrow_cand = matches!(
            tok.kind(),
            TokenKind::IdentifierName(_)
                | TokenKind::Keyword((
                    Keyword::Async | Keyword::Await | Keyword::Yield | Keyword::Of | Keyword::Let,
                    false
                ))
        );
        let is_open_paren = matches!(tok.kind(), TokenKind::Punctuator(Punctuator::OpenParen));

        // Check for single-identifier arrow function: `x => ...`
        if is_ident_arrow_cand {
            self.cursor.set_goal(InputElement::Div);
            let skip = self.skip_past_first()?;
            // Async arrow `async x => ...` or `async (...) => ...`: bail out cleanly.
            if is_async_kw {
                let no_lt = self
                    .cursor
                    .peek_is_line_terminator(skip, self.interner)?
                    .is_some_and(|lt| !lt);
                if no_lt {
                    let next_is_paren = matches!(
                        self.cursor.peek(1, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::OpenParen))
                    );
                    let next_is_ident = matches!(
                        self.cursor.peek(1, self.interner)?.map(Token::kind),
                        Some(
                            TokenKind::IdentifierName(_)
                                | TokenKind::Keyword((
                                    Keyword::Await | Keyword::Yield | Keyword::Of | Keyword::Let,
                                    _
                                ))
                        )
                    );
                    if next_is_paren {
                        if matches!(
                            self.cursor.peek(2, self.interner)?.map(Token::kind),
                            Some(TokenKind::Punctuator(Punctuator::CloseParen))
                        ) && matches!(
                            self.cursor.peek(3, self.interner)?.map(Token::kind),
                            Some(TokenKind::Punctuator(Punctuator::Arrow))
                        ) {
                            return Err(PreParseError::Bailout);
                        }
                    } else if next_is_ident
                        && matches!(
                            self.cursor.peek(2, self.interner)?.map(Token::kind),
                            Some(TokenKind::Punctuator(Punctuator::Arrow))
                        )
                    {
                        return Err(PreParseError::Bailout);
                    }
                }
            }
            let next_is_arrow = matches!(
                self.cursor
                    .peek_no_skip_line_term(skip, self.interner)?
                    .map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Arrow))
            );
            if next_is_arrow {
                let (param, param_pos) = self.parse_binding_identifier()?;
                self.cursor.advance(self.interner); // `=>`
                return self.parse_arrow_body(
                    &[param],
                    true,
                    false,
                    is_eval_or_arguments(param),
                    is_strict_reserved_sym(param),
                    param_pos,
                    allow_in,
                );
            }
        } else if is_open_paren {
            // Capture exact UTF-8 position of `(` before any `peek(1)` fills further lookahead so
            // speculative destructuring/default arrow parameter parsing can rewind cleanly at O(1).
            let saved_open =
                self.cursor
                    .utf8_state_after_peek0()
                    .and_then(|(src, rel_after, _, _)| {
                        let open_byte = rel_after.checked_sub(1)?;
                        (src.as_bytes().get(open_byte) == Some(&b'(')).then_some((
                            open_byte,
                            tok_start,
                            tok_linear_start,
                        ))
                    });
            // Fast check for `() => ...`
            if matches!(
                self.cursor.peek(1, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::CloseParen))
            ) {
                let close_pos = self
                    .cursor
                    .peek(1, self.interner)
                    .or_abrupt()?
                    .span()
                    .start();
                self.cursor.advance(self.interner); // `(`
                self.cursor.advance(self.interner); // `)`
                let is_arrow = matches!(
                    self.cursor
                        .peek_no_skip_line_term(0, self.interner)?
                        .map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Arrow))
                );
                if !is_arrow {
                    return Err(PreParseError::Syntax(Error::unexpected(
                        ")",
                        boa_ast::Span::new(tok_start, close_pos),
                        "parenthesized expression",
                    )));
                }
                self.cursor.advance(self.interner); // `=>`
                return self.parse_arrow_body(&[], true, false, false, false, tok_start, allow_in);
            }
            // Check for `(...rest) => ...`
            if matches!(
                self.cursor.peek(1, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Spread))
            ) {
                self.cursor.advance(self.interner); // `(`
                let (names, is_simple, has_dups, has_ea, has_res) =
                    self.parse_formal_parameters(Punctuator::CloseParen)?;
                self.cursor
                    .expect(Punctuator::CloseParen, "arrow parameters", self.interner)?;
                self.cursor
                    .peek_expect_no_lineterminator(0, "arrow function", self.interner)?;
                self.cursor
                    .expect(Punctuator::Arrow, "arrow function", self.interner)?;
                return self.parse_arrow_body(
                    &names, is_simple, has_dups, has_ea, has_res, tok_start, allow_in,
                );
            }
            // Check for parenthesized arrow parameter lists: `(a) =>`, `(a, b) =>`,
            // `([a, b]) =>`, `({ a, b }) =>`, `(a = 1, ...) =>`.
            if let Some(res) = self.try_parse_paren_arrow(saved_open, allow_in)? {
                return Ok(res);
            }
        }

        let lhs = self.parse_binary_expression(BP_COALESCE, allow_in, PreviousLogical::None)?;

        if let Some(tok) = self.cursor.peek(0, self.interner)? {
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::Question) => {
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(true)?;
                    self.cursor.expect(
                        Punctuator::Colon,
                        "conditional expression",
                        self.interner,
                    )?;
                    self.parse_assignment_expression(allow_in)?;
                    return Ok(ExprInfo::PLAIN);
                }
                TokenKind::Punctuator(p) if is_assignment_punctuator(p) => {
                    let pos = tok.span().start();
                    if p == Punctuator::Assign {
                        if !lhs.assignable && !lhs.destructurable {
                            return Err(PreParseError::Bailout);
                        }
                    } else if !lhs.assignable {
                        return Err(PreParseError::Syntax(Error::general(
                            "Invalid left-hand side in assignment",
                            pos,
                        )));
                    }
                    if self.strict && lhs.bare_ident.is_some_and(is_eval_or_arguments) {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "cannot assign to 'eval' or 'arguments' in strict mode".into(),
                            pos,
                        ))));
                    }
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(allow_in)?;
                    return Ok(ExprInfo::PLAIN);
                }
                TokenKind::Punctuator(Punctuator::Arrow) => {
                    // An unexpected `(complex) =>` arrow function (e.g. destructuring/default params):
                    // bail out cleanly to the full parser.
                    return Err(PreParseError::Bailout);
                }
                _ => {}
            }
        }

        Ok(lhs)
    }

    /// Lookahead and speculative parse for parenthesized arrow parameter lists:
    /// `(a) =>`, `(a, b) =>`, `([a, b]) =>`, `({ a, b }) =>`, `(a = 1, ...) =>`.
    ///
    /// If speculative parsing does not end with `) =>`, rewinds the cursor to `(` cleanly in O(1)
    /// when `saved_open` is available (zero bailout for `({ a: 1 })`, `(a, b)`, etc.).
    fn try_parse_paren_arrow(
        &mut self,
        saved_open: Option<(usize, Position, LinearPosition)>,
        allow_in: bool,
    ) -> PResult<Option<ExprInfo>> {
        let p1_kind = self.cursor.peek(1, self.interner)?.map(Token::kind);
        let p1_is_pattern = matches!(
            p1_kind,
            Some(TokenKind::Punctuator(
                Punctuator::OpenBracket | Punctuator::OpenBlock
            ))
        );
        let p1_is_ident = !p1_is_pattern
            && matches!(
                p1_kind,
                Some(
                    TokenKind::IdentifierName(_)
                        | TokenKind::Keyword((
                            Keyword::Async
                                | Keyword::Await
                                | Keyword::Yield
                                | Keyword::Of
                                | Keyword::Let,
                            false
                        ))
                )
            );
        if !p1_is_ident && !p1_is_pattern {
            return Ok(None);
        }

        if p1_is_ident {
            self.cursor.set_goal(InputElement::Div);
            let p2_kind = self.cursor.peek(2, self.interner)?.map(Token::kind);
            let p2_is_close =
                matches!(p2_kind, Some(TokenKind::Punctuator(Punctuator::CloseParen)));
            let p2_is_comma = matches!(p2_kind, Some(TokenKind::Punctuator(Punctuator::Comma)));
            let p2_is_assign = matches!(p2_kind, Some(TokenKind::Punctuator(Punctuator::Assign)));
            if p2_is_close
                && matches!(
                    self.cursor.peek(3, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Arrow))
                )
            {
                let open_pos = self.cursor.next(self.interner).or_abrupt()?.span().start();
                let (param, _) = self.parse_binding_identifier()?;
                self.cursor
                    .expect(Punctuator::CloseParen, "arrow parameters", self.interner)?;
                self.cursor
                    .peek_expect_no_lineterminator(0, "arrow function", self.interner)?;
                self.cursor
                    .expect(Punctuator::Arrow, "arrow function", self.interner)?;
                let res = self.parse_arrow_body(
                    &[param],
                    true,
                    false,
                    is_eval_or_arguments(param),
                    is_strict_reserved_sym(param),
                    open_pos,
                    allow_in,
                )?;
                return Ok(Some(res));
            }
            if !p2_is_comma && !p2_is_assign {
                return Ok(None);
            }
            if p2_is_comma {
                self.cursor.set_goal(InputElement::RegExp);
                let p3_kind = self.cursor.peek(3, self.interner)?.map(Token::kind);
                let p3_is_param_start = matches!(
                    p3_kind,
                    Some(
                        TokenKind::IdentifierName(_)
                            | TokenKind::Punctuator(
                                Punctuator::Spread
                                    | Punctuator::CloseParen
                                    | Punctuator::OpenBracket
                                    | Punctuator::OpenBlock
                            )
                            | TokenKind::Keyword((
                                Keyword::Async
                                    | Keyword::Await
                                    | Keyword::Yield
                                    | Keyword::Of
                                    | Keyword::Let,
                                false
                            ))
                    )
                );
                if !p3_is_param_start {
                    return Ok(None);
                }
            }
        }

        let Some((open_byte, open_pos, open_linear_pos)) = saved_open else {
            return Ok(None);
        };

        let old_contains_this = self.contains_this;
        let old_contains_new_target = self.contains_new_target;
        self.cursor.advance(self.interner); // `(`
        let parsed_params = self.parse_formal_parameters(Punctuator::CloseParen);
        let is_arrow = parsed_params.is_ok()
            && matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::CloseParen))
            )
            && {
                self.cursor.advance(self.interner); // `)`
                matches!(
                    self.cursor
                        .peek_no_skip_line_term(0, self.interner)?
                        .map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Arrow))
                )
            };

        if !is_arrow {
            self.cursor
                .reset_to_utf8(open_byte, open_pos, open_linear_pos);
            self.cursor.set_goal(InputElement::RegExp);
            self.contains_this = old_contains_this;
            self.contains_new_target = old_contains_new_target;
            return Ok(None);
        }

        let (names, is_simple, has_dups, has_ea, has_res) = parsed_params?;
        self.cursor.advance(self.interner); // `=>`
        let res = self.parse_arrow_body(
            &names, is_simple, has_dups, has_ea, has_res, open_pos, allow_in,
        )?;
        Ok(Some(res))
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn parse_arrow_body(
        &mut self,
        param_names: &[Sym],
        is_simple: bool,
        has_duplicates: bool,
        has_eval_or_args: bool,
        has_strict_reserved: bool,
        params_pos: Position,
        allow_in: bool,
    ) -> PResult<ExprInfo> {
        if has_duplicates {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Duplicate parameter name not allowed in arrow function".into(),
                params_pos,
            ))));
        }

        self.cursor.set_goal(InputElement::RegExp);
        if matches!(
            self.cursor.peek(0, self.interner)?.map(Token::kind),
            Some(TokenKind::Punctuator(Punctuator::OpenBlock))
        ) {
            self.cursor.advance(self.interner); // `{`
            let old_strict = self.strict;
            let old_allow_yield = self.allow_yield;
            let old_in_loop = self.in_loop;
            let old_in_switch = self.in_switch;
            let label_mark = self.label_stack.len();
            self.allow_yield = false;
            self.in_loop = false;
            self.in_switch = false;
            // Note: `nested_non_arrow_depth` is intentionally NOT incremented because arrows
            // inherit `this` and `new.target` from their enclosing non-arrow function!

            let lex_mark = self.lex_stack.len();
            let var_mark = self.var_stack.len();
            let body_res = self.parse_function_statement_list(true);
            let body_strict = self.strict;

            let param_lex_res = if body_res.is_ok() {
                let mut err = Ok(());
                for &(lex_sym, is_fn) in &self.lex_stack[lex_mark..] {
                    if !is_fn && param_names.contains(&lex_sym) {
                        err = Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "duplicate parameter and lexical binding".into(),
                            params_pos,
                        ))));
                        break;
                    }
                }
                err
            } else {
                Ok(())
            };

            self.lex_stack.truncate(lex_mark);
            self.var_stack.truncate(var_mark);
            self.label_stack.truncate(label_mark);
            self.strict = old_strict;
            self.cursor.set_strict(old_strict);
            self.allow_yield = old_allow_yield;
            self.in_loop = old_in_loop;
            self.in_switch = old_in_switch;

            let body_has_use_strict = body_res?;
            param_lex_res?;

            self.cursor
                .expect(Punctuator::CloseBlock, "arrow function", self.interner)?;

            if body_has_use_strict && !is_simple {
                return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                    "Illegal 'use strict' directive in function with non-simple parameter list"
                        .into(),
                    params_pos,
                ))));
            }
            if body_strict && (has_eval_or_args || has_strict_reserved) {
                return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                    "unexpected identifier in strict mode".into(),
                    params_pos,
                ))));
            }
        } else {
            let old_allow_yield = self.allow_yield;
            self.allow_yield = false;
            let res = self.parse_assignment_expression(allow_in);
            self.allow_yield = old_allow_yield;
            res?;
        }
        Ok(ExprInfo::PLAIN)
    }

    fn parse_binary_expression(
        &mut self,
        min_bp: u8,
        allow_in: bool,
        mut previous: PreviousLogical,
    ) -> PResult<ExprInfo> {
        self.cursor.set_goal(InputElement::RegExp);
        if min_bp <= BP_RELATIONAL && allow_in {
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            if matches!(tok.kind(), TokenKind::PrivateIdentifier(_)) {
                return Err(PreParseError::Bailout);
            }
        }

        let mut lhs = self.parse_exponentiation_expression()?;
        self.cursor.set_goal(InputElement::Div);

        while let Some(tok) = self.cursor.peek(0, self.interner)? {
            let kind = tok.kind();
            let Some((lbp, rbp, op)) = infix_binding_power(kind, allow_in) else {
                if min_bp <= BP_RELATIONAL
                    && matches!(
                        *kind,
                        TokenKind::Keyword((Keyword::InstanceOf | Keyword::In, true))
                    )
                {
                    return Err(PreParseError::Syntax(Error::general(
                        "Keyword must not contain escaped characters",
                        tok.span().start(),
                    )));
                }
                break;
            };

            if lbp < min_bp {
                break;
            }

            let next_prev = match op {
                BinaryOp::Logical(LogicalOp::And) => {
                    if previous == PreviousLogical::Coalesce {
                        return Err(PreParseError::Syntax(Error::expected(
                            ["??".to_owned()],
                            tok.to_string(self.interner),
                            tok.span(),
                            "logical expression (cannot use '??' without parentheses within '||' or '&&')",
                        )));
                    }
                    previous = PreviousLogical::Logical;
                    PreviousLogical::None
                }
                BinaryOp::Logical(LogicalOp::Or) => {
                    if previous == PreviousLogical::Coalesce {
                        return Err(PreParseError::Syntax(Error::expected(
                            ["??".to_owned()],
                            tok.to_string(self.interner),
                            tok.span(),
                            "logical expression (cannot use '??' without parentheses within '||' or '&&')",
                        )));
                    }
                    previous = PreviousLogical::Logical;
                    PreviousLogical::Logical
                }
                BinaryOp::Logical(LogicalOp::Coalesce) => {
                    if previous == PreviousLogical::Logical {
                        return Err(PreParseError::Syntax(Error::expected(
                            ["&&".to_owned(), "||".to_owned()],
                            tok.to_string(self.interner),
                            tok.span(),
                            "cannot use '??' unparenthesized within '||' or '&&'",
                        )));
                    }
                    previous = PreviousLogical::Coalesce;
                    PreviousLogical::None
                }
                _ => PreviousLogical::None,
            };

            self.cursor.advance(self.interner);
            self.parse_binary_expression(rbp, allow_in, next_prev)?;
            self.cursor.set_goal(InputElement::Div);
            lhs = ExprInfo::PLAIN;
        }

        Ok(lhs)
    }

    fn parse_exponentiation_expression(&mut self) -> PResult<ExprInfo> {
        let lhs = self.parse_unary_expression()?;
        if let Some(tok) = self.cursor.peek(0, self.interner)?
            && matches!(tok.kind(), TokenKind::Punctuator(Punctuator::Exp))
        {
            if lhs.is_unary {
                return Err(PreParseError::Syntax(Error::general(
                    "Unary operator used immediately before exponentiation expression",
                    tok.span().start(),
                )));
            }
            self.cursor.advance(self.interner);
            self.parse_exponentiation_expression()?;
            return Ok(ExprInfo::PLAIN);
        }
        Ok(lhs)
    }

    fn parse_unary_expression(&mut self) -> PResult<ExprInfo> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *tok.kind() {
            TokenKind::Keyword((Keyword::Delete, false)) => {
                let pos = tok.span().start();
                self.cursor.advance(self.interner);
                let inner = self.parse_unary_expression()?;
                if self.strict && inner.bare_ident.is_some() {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "Delete of an unqualified identifier in strict mode".into(),
                        pos,
                    ))));
                }
                Ok(ExprInfo {
                    is_unary: true,
                    ..ExprInfo::PLAIN
                })
            }
            TokenKind::Keyword((Keyword::Void | Keyword::TypeOf, false))
            | TokenKind::Punctuator(
                Punctuator::Add | Punctuator::Sub | Punctuator::Not | Punctuator::Neg,
            ) => {
                self.cursor.advance(self.interner);
                self.parse_unary_expression()?;
                Ok(ExprInfo {
                    is_unary: true,
                    ..ExprInfo::PLAIN
                })
            }
            TokenKind::Punctuator(Punctuator::Inc | Punctuator::Dec) => {
                let pos = tok.span().start();
                self.cursor.advance(self.interner);
                let inner = self.parse_unary_expression()?;
                if !inner.assignable {
                    return Err(PreParseError::Syntax(Error::general(
                        "Invalid left-hand side expression in prefix operation",
                        pos,
                    )));
                }
                if self.strict && inner.bare_ident.is_some_and(is_eval_or_arguments) {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "Invalid update of 'eval' or 'arguments' in strict mode".into(),
                        pos,
                    ))));
                }
                Ok(ExprInfo {
                    is_unary: true,
                    ..ExprInfo::PLAIN
                })
            }
            TokenKind::Keyword((Keyword::Delete | Keyword::Void | Keyword::TypeOf, true)) => {
                Err(PreParseError::Bailout)
            }
            _ => {
                let lhs = self.parse_lhs_expression()?;
                self.cursor.set_goal(InputElement::Div);
                if let Some(tok) = self.cursor.peek_no_skip_line_term(0, self.interner)?
                    && matches!(
                        tok.kind(),
                        TokenKind::Punctuator(Punctuator::Inc | Punctuator::Dec)
                    )
                {
                    let pos = tok.span().start();
                    if !lhs.assignable {
                        return Err(PreParseError::Syntax(Error::general(
                            "Invalid left-hand side expression in postfix operation",
                            pos,
                        )));
                    }
                    if self.strict && lhs.bare_ident.is_some_and(is_eval_or_arguments) {
                        return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                            "Invalid update of 'eval' or 'arguments' in strict mode".into(),
                            pos,
                        ))));
                    }
                    self.cursor.advance(self.interner);
                    self.cursor.set_goal(InputElement::Div);
                    return Ok(ExprInfo::PLAIN);
                }
                Ok(lhs)
            }
        }
    }

    fn parse_lhs_expression(&mut self) -> PResult<ExprInfo> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;

        let mut lhs = match *tok.kind() {
            TokenKind::Keyword((Keyword::New, false)) => {
                self.cursor.advance(self.interner);
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Dot))
                ) {
                    self.cursor.advance(self.interner);
                    let target = self.cursor.next(self.interner).or_abrupt()?;
                    if !matches!(
                        target.kind(),
                        TokenKind::IdentifierName((Sym::TARGET, escaped)) if !escaped.0
                    ) {
                        return Err(PreParseError::Syntax(Error::expected(
                            ["target".to_owned()],
                            target.to_string(self.interner),
                            target.span(),
                            "new.target",
                        )));
                    }
                    if self.nested_non_arrow_depth == 0 {
                        self.contains_new_target = true;
                    }
                    ExprInfo::PLAIN
                } else {
                    self.parse_new_target_callee()?;
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::OpenParen))
                    ) {
                        self.parse_arguments()?;
                    }
                    ExprInfo::PLAIN
                }
            }
            TokenKind::Keyword((Keyword::Super | Keyword::Import, _)) => {
                return Err(PreParseError::Bailout);
            }
            _ => self.parse_primary_expression()?,
        };

        self.parse_call_and_member_tail(&mut lhs, true)?;
        Ok(lhs)
    }

    /// Parses the callee expression of `new Callee(...)` without consuming call `(` arguments.
    fn parse_new_target_callee(&mut self) -> PResult<()> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        let mut lhs = if matches!(tok.kind(), TokenKind::Keyword((Keyword::New, false))) {
            self.cursor.advance(self.interner);
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Dot))
            ) {
                self.cursor.advance(self.interner);
                let target = self.cursor.next(self.interner).or_abrupt()?;
                if !matches!(
                    target.kind(),
                    TokenKind::IdentifierName((Sym::TARGET, escaped)) if !escaped.0
                ) {
                    return Err(PreParseError::Syntax(Error::expected(
                        ["target".to_owned()],
                        target.to_string(self.interner),
                        target.span(),
                        "new.target",
                    )));
                }
                if self.nested_non_arrow_depth == 0 {
                    self.contains_new_target = true;
                }
                ExprInfo::PLAIN
            } else {
                self.parse_new_target_callee()?;
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::OpenParen))
                ) {
                    self.parse_arguments()?;
                }
                ExprInfo::PLAIN
            }
        } else if matches!(
            tok.kind(),
            TokenKind::Keyword((Keyword::Super | Keyword::Import, _))
        ) {
            return Err(PreParseError::Bailout);
        } else {
            self.parse_primary_expression()?
        };
        self.parse_call_and_member_tail(&mut lhs, false)?;
        Ok(())
    }

    fn parse_call_and_member_tail(&mut self, lhs: &mut ExprInfo, allow_call: bool) -> PResult<()> {
        let mut in_optional = false;
        loop {
            self.cursor.set_goal(InputElement::Div);
            let Some(tok) = self.cursor.peek(0, self.interner)? else {
                break;
            };
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::Dot) => {
                    self.cursor.advance(self.interner);
                    let prop = self.cursor.next(self.interner).or_abrupt()?;
                    match prop.kind() {
                        TokenKind::IdentifierName(_)
                        | TokenKind::Keyword(_)
                        | TokenKind::BooleanLiteral(_)
                        | TokenKind::NullLiteral(_) => {}
                        TokenKind::PrivateIdentifier(_) => return Err(PreParseError::Bailout),
                        _ => {
                            return Err(PreParseError::Syntax(Error::expected(
                                ["identifier".to_owned()],
                                prop.to_string(self.interner),
                                prop.span(),
                                "property access",
                            )));
                        }
                    }
                    *lhs = if in_optional {
                        ExprInfo::PLAIN
                    } else {
                        ExprInfo::MEMBER
                    };
                }
                TokenKind::Punctuator(Punctuator::OpenBracket) => {
                    self.cursor.advance(self.interner);
                    self.parse_expression(true)?;
                    self.cursor.expect(
                        Punctuator::CloseBracket,
                        "computed access",
                        self.interner,
                    )?;
                    *lhs = if in_optional {
                        ExprInfo::PLAIN
                    } else {
                        ExprInfo::MEMBER
                    };
                }
                TokenKind::Punctuator(Punctuator::OpenParen) if allow_call => {
                    if lhs.is_eval_ref {
                        // Direct `eval(...)`: bail out to full parser so direct-eval scope
                        // flags and escaping are handled identically.
                        return Err(PreParseError::Bailout);
                    }
                    self.parse_arguments()?;
                    *lhs = ExprInfo::PLAIN;
                }
                TokenKind::Punctuator(Punctuator::Optional) if allow_call => {
                    in_optional = true;
                    self.cursor.advance(self.interner);
                    let next = self.cursor.peek(0, self.interner).or_abrupt()?;
                    match *next.kind() {
                        TokenKind::Punctuator(Punctuator::OpenBracket) => {
                            self.cursor.advance(self.interner);
                            self.parse_expression(true)?;
                            self.cursor.expect(
                                Punctuator::CloseBracket,
                                "optional computed access",
                                self.interner,
                            )?;
                        }
                        TokenKind::Punctuator(Punctuator::OpenParen) => {
                            self.parse_arguments()?;
                        }
                        TokenKind::IdentifierName(_)
                        | TokenKind::Keyword(_)
                        | TokenKind::BooleanLiteral(_)
                        | TokenKind::NullLiteral(_) => {
                            self.cursor.advance(self.interner);
                        }
                        TokenKind::PrivateIdentifier(_) => return Err(PreParseError::Bailout),
                        _ => {
                            return Err(PreParseError::Syntax(Error::expected(
                                ["identifier".to_owned()],
                                next.to_string(self.interner),
                                next.span(),
                                "optional chaining",
                            )));
                        }
                    }
                    *lhs = ExprInfo::PLAIN;
                }
                TokenKind::TemplateNoSubstitution(_) | TokenKind::TemplateMiddle(_) => {
                    // Tagged template literal needs `tagged_template_identifier` allocation: bail out.
                    return Err(PreParseError::Bailout);
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn parse_arguments(&mut self) -> PResult<()> {
        self.cursor
            .expect(Punctuator::OpenParen, "arguments", self.interner)?;
        loop {
            self.cursor.set_goal(InputElement::RegExp);
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::CloseParen)) {
                self.cursor.advance(self.interner);
                return Ok(());
            }
            if matches!(tok.kind(), TokenKind::Punctuator(Punctuator::Spread)) {
                self.cursor.advance(self.interner);
            }
            self.parse_assignment_expression(true)?;
            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Comma))
            ) {
                self.cursor.advance(self.interner);
            } else {
                self.cursor
                    .expect(Punctuator::CloseParen, "arguments", self.interner)?;
                return Ok(());
            }
        }
    }

    fn parse_primary_expression(&mut self) -> PResult<ExprInfo> {
        let info = self.parse_primary_expression_inner()?;
        self.cursor.set_goal(InputElement::Div);
        Ok(info)
    }

    fn parse_primary_expression_inner(&mut self) -> PResult<ExprInfo> {
        self.cursor.set_goal(InputElement::RegExp);
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *tok.kind() {
            TokenKind::Keyword((Keyword::This, false)) => {
                self.cursor.advance(self.interner);
                if self.nested_non_arrow_depth == 0 {
                    self.contains_this = true;
                }
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::BooleanLiteral(_)
            | TokenKind::NullLiteral(_)
            | TokenKind::NumericLiteral(_)
            | TokenKind::StringLiteral(_)
            | TokenKind::RegularExpressionLiteral(_, _) => {
                self.cursor.advance(self.interner);
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::Punctuator(div @ (Punctuator::Div | Punctuator::AssignDiv)) => {
                let start_group = tok.start_group();
                self.cursor.advance(self.interner);
                let _regex = self.cursor.lex_regex(
                    start_group,
                    self.interner,
                    div == Punctuator::AssignDiv,
                )?;
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::TemplateNoSubstitution(tpl) => {
                let pos = tok.span().start();
                if tpl.cooked().is_none() {
                    return Err(PreParseError::Syntax(Error::general(
                        "invalid escape in template literal",
                        pos,
                    )));
                }
                self.cursor.advance(self.interner);
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::TemplateMiddle(tpl) => {
                let pos = tok.span().start();
                if tpl.cooked().is_none() {
                    return Err(PreParseError::Syntax(Error::general(
                        "invalid escape in template literal",
                        pos,
                    )));
                }
                self.cursor.advance(self.interner);
                self.parse_template_literal_tail()?;
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::IdentifierName((sym, escaped)) => {
                if escaped.0 {
                    return Err(PreParseError::Bailout);
                }
                let pos = tok.span().start();
                if self.strict && is_strict_reserved_sym(sym) {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected strict mode reserved word".into(),
                        pos,
                    ))));
                }
                self.cursor.advance(self.interner);
                self.record_ref(sym);
                Ok(ExprInfo::ident(sym))
            }
            TokenKind::Keyword((Keyword::Async, false)) => {
                self.cursor.set_goal(InputElement::Div);
                let skip = self.skip_past_first()?;
                let is_async_fn = self
                    .cursor
                    .peek_is_line_terminator(skip, self.interner)?
                    .is_some_and(|lt| !lt)
                    && matches!(
                        self.cursor.peek(1, self.interner)?.map(Token::kind),
                        Some(TokenKind::Keyword((Keyword::Function, false)))
                    );
                if is_async_fn {
                    return Err(PreParseError::Bailout);
                }
                self.cursor.advance(self.interner);
                self.record_ref(Sym::ASYNC);
                Ok(ExprInfo::ident(Sym::ASYNC))
            }
            TokenKind::Keyword((Keyword::Of, false)) => {
                self.cursor.advance(self.interner);
                self.record_ref(Sym::OF);
                Ok(ExprInfo::ident(Sym::OF))
            }
            TokenKind::Keyword((Keyword::Await, false)) => {
                self.cursor.advance(self.interner);
                self.record_ref(Sym::AWAIT);
                Ok(ExprInfo::ident(Sym::AWAIT))
            }
            TokenKind::Keyword((Keyword::Yield, false)) => {
                if self.strict || self.allow_yield {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected 'yield' in strict mode or generator".into(),
                        tok.span().start(),
                    ))));
                }
                self.cursor.advance(self.interner);
                self.record_ref(Sym::YIELD);
                Ok(ExprInfo::ident(Sym::YIELD))
            }
            TokenKind::Keyword((Keyword::Let, false)) => {
                if self.strict {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected 'let' in strict mode".into(),
                        tok.span().start(),
                    ))));
                }
                self.cursor.advance(self.interner);
                self.record_ref(Sym::LET);
                Ok(ExprInfo::ident(Sym::LET))
            }
            TokenKind::Keyword((Keyword::Function, false)) => {
                self.cursor.advance(self.interner);
                let is_generator = matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Mul))
                );
                if is_generator {
                    self.cursor.advance(self.interner);
                }
                let old_allow_yield = self.allow_yield;
                if is_generator {
                    self.allow_yield = true;
                }
                let fn_name = match self.cursor.peek(0, self.interner)?.map(Token::kind) {
                    Some(
                        TokenKind::IdentifierName(_)
                        | TokenKind::Keyword((
                            Keyword::Async
                            | Keyword::Await
                            | Keyword::Yield
                            | Keyword::Of
                            | Keyword::Let,
                            false,
                        )),
                    ) => match self.parse_binding_identifier() {
                        Ok(v) => Some(v),
                        Err(e) => {
                            self.allow_yield = old_allow_yield;
                            return Err(e);
                        }
                    },
                    _ => None,
                };
                self.allow_yield = old_allow_yield;
                self.parse_nested_function_tail(true, is_generator, fn_name)?;
                Ok(ExprInfo::PLAIN)
            }
            TokenKind::Keyword((Keyword::Class, _)) => Err(PreParseError::Bailout),
            TokenKind::Punctuator(Punctuator::OpenParen) => {
                self.cursor.advance(self.interner);
                let mut inner = self.parse_expression(true)?;
                // Handle trailing comma in arrow parameters `(a, b,) =>` by bailing out cleanly.
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Comma))
                ) {
                    return Err(PreParseError::Bailout);
                }
                self.cursor.expect(
                    Punctuator::CloseParen,
                    "parenthesized expression",
                    self.interner,
                )?;
                // Parenthesized expressions cannot be destructuring targets (`({a}) = x` is invalid),
                // and cannot be `is_unary` for `-a ** b`, while `(eval)()` is still a direct eval
                // and `(x) = 1` / `delete (x)` still preserve `assignable` and `bare_ident`!
                inner.is_unary = false;
                inner.destructurable = false;
                Ok(inner)
            }
            TokenKind::Punctuator(Punctuator::OpenBracket) => {
                self.cursor.advance(self.interner);
                self.parse_array_literal()
            }
            TokenKind::Punctuator(Punctuator::OpenBlock) => {
                self.cursor.advance(self.interner);
                self.parse_object_literal()
            }
            _ => Err(PreParseError::Syntax(Error::unexpected(
                tok.to_string(self.interner),
                tok.span(),
                "primary expression",
            ))),
        }
    }

    fn parse_template_literal_tail(&mut self) -> PResult<()> {
        loop {
            self.parse_expression(true)?;
            let close =
                self.cursor
                    .expect(Punctuator::CloseBlock, "template literal", self.interner)?;
            let start_group = close.start_group();
            let next = self.cursor.lex_template(start_group, self.interner)?;
            match *next.kind() {
                TokenKind::TemplateNoSubstitution(tpl) => {
                    if tpl.cooked().is_none() {
                        return Err(PreParseError::Syntax(Error::general(
                            "invalid escape in template literal",
                            next.span().start(),
                        )));
                    }
                    return Ok(());
                }
                TokenKind::TemplateMiddle(tpl) => {
                    if tpl.cooked().is_none() {
                        return Err(PreParseError::Syntax(Error::general(
                            "invalid escape in template literal",
                            next.span().start(),
                        )));
                    }
                }
                _ => {
                    return Err(PreParseError::Syntax(Error::unexpected(
                        next.to_string(self.interner),
                        next.span(),
                        "template literal",
                    )));
                }
            }
        }
    }

    fn parse_array_literal(&mut self) -> PResult<ExprInfo> {
        let mut all_simple_targets = true;
        loop {
            self.cursor.set_goal(InputElement::RegExp);
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::CloseBracket) => {
                    self.cursor.advance(self.interner);
                    return Ok(ExprInfo {
                        destructurable: all_simple_targets,
                        ..ExprInfo::PLAIN
                    });
                }
                TokenKind::Punctuator(Punctuator::Comma) => {
                    self.cursor.advance(self.interner);
                }
                TokenKind::Punctuator(Punctuator::Spread) => {
                    self.cursor.advance(self.interner);
                    let elem = self.parse_assignment_expression(true)?;
                    if !elem.assignable {
                        all_simple_targets = false;
                    }
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Comma))
                    ) {
                        all_simple_targets = false;
                        self.cursor.advance(self.interner);
                    } else {
                        self.cursor.expect(
                            Punctuator::CloseBracket,
                            "array literal",
                            self.interner,
                        )?;
                        return Ok(ExprInfo {
                            destructurable: all_simple_targets,
                            ..ExprInfo::PLAIN
                        });
                    }
                }
                _ => {
                    let elem = self.parse_assignment_expression(true)?;
                    if !elem.assignable && !elem.destructurable {
                        all_simple_targets = false;
                    }
                    if matches!(
                        self.cursor.peek(0, self.interner)?.map(Token::kind),
                        Some(TokenKind::Punctuator(Punctuator::Comma))
                    ) {
                        self.cursor.advance(self.interner);
                    } else {
                        self.cursor.expect(
                            Punctuator::CloseBracket,
                            "array literal",
                            self.interner,
                        )?;
                        return Ok(ExprInfo {
                            destructurable: all_simple_targets,
                            ..ExprInfo::PLAIN
                        });
                    }
                }
            }
        }
    }

    fn parse_object_literal(&mut self) -> PResult<ExprInfo> {
        let mut has_proto = false;
        let mut all_simple_targets = true;
        loop {
            self.cursor.set_goal(InputElement::RegExp);
            let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
            match *tok.kind() {
                TokenKind::Punctuator(Punctuator::CloseBlock) => {
                    self.cursor.advance(self.interner);
                    return Ok(ExprInfo {
                        destructurable: all_simple_targets,
                        ..ExprInfo::PLAIN
                    });
                }
                TokenKind::Punctuator(Punctuator::Spread) => {
                    self.cursor.advance(self.interner);
                    let elem = self.parse_assignment_expression(true)?;
                    if !elem.assignable {
                        all_simple_targets = false;
                    }
                }
                TokenKind::Punctuator(Punctuator::Mul) => {
                    // Generator method `*foo() {}` — bail out cleanly.
                    return Err(PreParseError::Bailout);
                }
                _ => {
                    let prop_target = self.parse_object_property(&mut has_proto)?;
                    if !prop_target {
                        all_simple_targets = false;
                    }
                }
            }

            if matches!(
                self.cursor.peek(0, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(Punctuator::Comma))
            ) {
                self.cursor.advance(self.interner);
            } else {
                self.cursor
                    .expect(Punctuator::CloseBlock, "object literal", self.interner)?;
                return Ok(ExprInfo {
                    destructurable: all_simple_targets,
                    ..ExprInfo::PLAIN
                });
            }
        }
    }

    /// Parses a single property definition inside an object literal. Returns `true` if the property
    /// is valid as part of a simple destructuring assignment target.
    fn parse_object_property(&mut self, has_proto: &mut bool) -> PResult<bool> {
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        let is_get = matches!(
            tok.kind(),
            TokenKind::IdentifierName((Sym::GET, escaped)) if !escaped.0
        );
        let is_set = !is_get
            && matches!(
                tok.kind(),
                TokenKind::IdentifierName((Sym::SET, escaped)) if !escaped.0
            );
        let is_async = matches!(tok.kind(), TokenKind::Keyword((Keyword::Async, false)));

        // Check `get prop()` / `set prop(v)` prefixes.
        let is_get_set = (is_get || is_set)
            && !matches!(
                self.cursor.peek(1, self.interner)?.map(Token::kind),
                Some(TokenKind::Punctuator(
                    Punctuator::Colon
                        | Punctuator::OpenParen
                        | Punctuator::Comma
                        | Punctuator::CloseBlock
                        | Punctuator::Assign
                ))
            );
        if is_get_set {
            self.cursor.advance(self.interner); // `get` or `set`
            self.parse_object_property_name()?;
            let open =
                self.cursor
                    .expect(Punctuator::OpenParen, "accessor method", self.interner)?;
            if is_get {
                self.cursor
                    .expect(Punctuator::CloseParen, "getter", self.interner)?;
                self.parse_method_body(&[], true, false, false, false, open.span().start())?;
            } else {
                let mut names = Vec::new();
                let mut is_simple = true;
                self.parse_binding_pattern_collect(&mut names, &mut is_simple)?;
                if matches!(
                    self.cursor.peek(0, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(Punctuator::Assign))
                ) {
                    is_simple = false;
                    self.cursor.advance(self.interner);
                    self.parse_assignment_expression(true)?;
                }
                self.cursor
                    .expect(Punctuator::CloseParen, "setter", self.interner)?;
                let has_ea = names.iter().copied().any(is_eval_or_arguments);
                let has_res = names.iter().copied().any(is_strict_reserved_sym);
                self.parse_method_body(
                    &names,
                    is_simple,
                    false,
                    has_ea,
                    has_res,
                    open.span().start(),
                )?;
            }
            return Ok(false);
        }

        if is_async {
            let skip = self.skip_past_first()?;
            if self
                .cursor
                .peek_is_line_terminator(skip, self.interner)?
                .is_some_and(|lt| !lt)
                && !matches!(
                    self.cursor.peek(1, self.interner)?.map(Token::kind),
                    Some(TokenKind::Punctuator(
                        Punctuator::Colon
                            | Punctuator::OpenParen
                            | Punctuator::Comma
                            | Punctuator::CloseBlock
                            | Punctuator::Assign
                    ))
                )
            {
                return Err(PreParseError::Bailout);
            }
        }

        // Shorthand identifier `{ a }` or `{ a = default }` (CoverInitializedName -> bailout!)
        // or `{ a: val }` or `{ a() {} }`.
        let next_kind = self.cursor.peek(1, self.interner)?.map(Token::kind);
        if matches!(
            next_kind,
            Some(TokenKind::Punctuator(
                Punctuator::Comma | Punctuator::CloseBlock
            ))
        ) {
            let sym = self.parse_identifier_reference_sym()?;
            self.record_ref(sym);
            // In strict mode, `{ eval }` is a valid object literal expression but invalid as a
            // destructuring assignment target; mark non-destructurable so `({ eval } = x)` bails out.
            return Ok(!(self.strict && is_eval_or_arguments(sym)));
        }
        if matches!(next_kind, Some(TokenKind::Punctuator(Punctuator::Assign))) {
            // CoverInitializedName `{ a = 1 }`: valid only inside destructuring assignment,
            // syntax error in ordinary object literal; bail out cleanly to full parser!
            return Err(PreParseError::Bailout);
        }

        let is_proto_key = self.parse_object_property_name()?;

        match self.cursor.peek(0, self.interner).or_abrupt()?.kind() {
            TokenKind::Punctuator(Punctuator::Colon) => {
                self.cursor.advance(self.interner);
                if is_proto_key {
                    if *has_proto {
                        // Duplicate `__proto__` is an error in object literals but allowed in
                        // destructuring assignment targets; bail out to let full parser distinguish.
                        return Err(PreParseError::Bailout);
                    }
                    *has_proto = true;
                }
                let val = self.parse_assignment_expression(true)?;
                Ok(val.assignable || val.destructurable)
            }
            TokenKind::Punctuator(Punctuator::OpenParen) => {
                let open_pos = self.cursor.next(self.interner).or_abrupt()?.span().end();
                let (names, is_simple, has_dups, has_ea, has_res) =
                    self.parse_formal_parameters(Punctuator::CloseParen)?;
                self.cursor
                    .expect(Punctuator::CloseParen, "object method", self.interner)?;
                self.parse_method_body(&names, is_simple, has_dups, has_ea, has_res, open_pos)?;
                Ok(false)
            }
            _ => {
                let unexpected = self.cursor.peek(0, self.interner).or_abrupt()?;
                Err(PreParseError::Syntax(Error::expected(
                    [":".to_owned(), "(".to_owned()],
                    unexpected.to_string(self.interner),
                    unexpected.span(),
                    "object literal",
                )))
            }
        }
    }

    fn parse_identifier_reference_sym(&mut self) -> PResult<Sym> {
        let tok = self.cursor.next(self.interner).or_abrupt()?;
        let pos = tok.span().start();
        let sym = match *tok.kind() {
            TokenKind::IdentifierName((sym, escaped)) => {
                if escaped.0 {
                    return Err(PreParseError::Bailout);
                }
                if self.strict && is_strict_reserved_sym(sym) {
                    return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "unexpected strict mode reserved word".into(),
                        pos,
                    ))));
                }
                sym
            }
            TokenKind::Keyword((Keyword::Async, false)) => Sym::ASYNC,
            TokenKind::Keyword((Keyword::Of, false)) => Sym::OF,
            TokenKind::Keyword((Keyword::Await, false)) => Sym::AWAIT,
            TokenKind::Keyword((Keyword::Yield, false)) if !self.strict && !self.allow_yield => {
                Sym::YIELD
            }
            TokenKind::Keyword((Keyword::Let, false)) if !self.strict => Sym::LET,
            TokenKind::Keyword((_, true)) => return Err(PreParseError::Bailout),
            _ => {
                return Err(PreParseError::Syntax(Error::expected(
                    ["identifier".to_owned()],
                    tok.to_string(self.interner),
                    tok.span(),
                    "identifier reference",
                )));
            }
        };
        Ok(sym)
    }

    /// Parses an object property name, returning `true` if it is a non-computed `__proto__` key.
    fn parse_object_property_name(&mut self) -> PResult<bool> {
        let tok = self.cursor.peek(0, self.interner).or_abrupt()?;
        match *tok.kind() {
            TokenKind::Punctuator(Punctuator::OpenBracket) => {
                self.cursor.advance(self.interner);
                self.parse_assignment_expression(true)?;
                self.cursor
                    .expect(Punctuator::CloseBracket, "computed property", self.interner)?;
                Ok(false)
            }
            TokenKind::StringLiteral((sym, _)) | TokenKind::IdentifierName((sym, _)) => {
                self.cursor.advance(self.interner);
                Ok(sym == Sym::__PROTO__)
            }
            TokenKind::NumericLiteral(_)
            | TokenKind::Keyword(_)
            | TokenKind::BooleanLiteral(_)
            | TokenKind::NullLiteral(_) => {
                self.cursor.advance(self.interner);
                Ok(false)
            }
            _ => Err(PreParseError::Syntax(Error::expected(
                ["property name".to_owned()],
                tok.to_string(self.interner),
                tok.span(),
                "object literal",
            ))),
        }
    }

    #[allow(clippy::fn_params_excessive_bools)]
    fn parse_method_body(
        &mut self,
        param_names: &[Sym],
        is_simple: bool,
        has_duplicates: bool,
        has_eval_or_args: bool,
        has_strict_reserved: bool,
        params_pos: Position,
    ) -> PResult<()> {
        if has_duplicates {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Duplicate parameter name not allowed in method".into(),
                params_pos,
            ))));
        }
        self.cursor
            .expect(Punctuator::OpenBlock, "method", self.interner)?;
        let old_strict = self.strict;
        let old_allow_yield = self.allow_yield;
        let old_in_loop = self.in_loop;
        let old_in_switch = self.in_switch;
        let label_mark = self.label_stack.len();
        self.allow_yield = false;
        self.in_loop = false;
        self.in_switch = false;
        self.nested_non_arrow_depth += 1;

        let lex_mark = self.lex_stack.len();
        let var_mark = self.var_stack.len();
        let body_res = self.parse_function_statement_list(true);
        let body_strict = self.strict;

        let param_lex_res = if body_res.is_ok() {
            let mut err = Ok(());
            for &(lex_sym, is_fn) in &self.lex_stack[lex_mark..] {
                if !is_fn && param_names.contains(&lex_sym) {
                    err = Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                        "duplicate parameter and lexical binding".into(),
                        params_pos,
                    ))));
                    break;
                }
            }
            err
        } else {
            Ok(())
        };

        self.lex_stack.truncate(lex_mark);
        self.var_stack.truncate(var_mark);
        self.label_stack.truncate(label_mark);
        self.strict = old_strict;
        self.cursor.set_strict(old_strict);
        self.allow_yield = old_allow_yield;
        self.in_loop = old_in_loop;
        self.in_switch = old_in_switch;
        self.nested_non_arrow_depth -= 1;

        let body_has_use_strict = body_res?;
        param_lex_res?;

        self.cursor
            .expect(Punctuator::CloseBlock, "method", self.interner)?;
        if body_has_use_strict && !is_simple {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "Illegal 'use strict' directive in function with non-simple parameter list".into(),
                params_pos,
            ))));
        }
        if body_strict && (has_eval_or_args || has_strict_reserved) {
            return Err(PreParseError::Syntax(Error::lex(LexError::Syntax(
                "unexpected identifier in strict mode".into(),
                params_pos,
            ))));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Parser, Source};
    use boa_ast::{
        StatementListItem,
        declaration::Declaration,
        expression::{Call, Expression},
        scope::Scope,
    };
    use boa_interner::Interner;

    fn parse_lazy_script(src: &str) -> Result<(boa_ast::Script, Interner), crate::Error> {
        let mut interner = Interner::new();
        let mut parser = Parser::new(Source::from_bytes(src));
        parser.set_lazy_preparse(true);
        let scope = Scope::new_global();
        let script = parser.parse_script(&scope, &mut interner)?;
        Ok((script, interner))
    }

    fn first_fn_body(script: &boa_ast::Script) -> &boa_ast::function::FunctionBody {
        match &script.statements().statements()[0] {
            StatementListItem::Declaration(d) => match d.as_ref() {
                Declaration::FunctionDeclaration(f) => f.body(),
                other => panic!("expected FunctionDeclaration, got {other:?}"),
            },
            other => panic!("expected Declaration, got {other:?}"),
        }
    }

    #[test]
    fn lazy_preparse_hits_common_functions_including_div_and_regex() {
        let src = r#"
            function compute(a, b, arr) {
                let sum = a / b;
                sum /= 2;
                const re1 = /foo\/bar/gi;
                const re2 = a + /baz/m.source.length;
                const s = "10" / 2;
                lbl: a / b;
                const p = (a / b);
                const c = (a, /xyz/);
                const d = foo() / 2 + arr[0] / 3;
                const tpl = `v=${a / b}`;
                const fn1 = x => x / 2;
                const fn2 = (x, y) => {
                    return x / y;
                };
                if (re1.test("foo")) {
                    return /ret/g;
                }
                return sum + re2 + s + p + c.source.length + d + tpl.length + fn1(4) + fn2(8, 2);
            }
        "#;
        let (script, _) = parse_lazy_script(src).expect("should parse cleanly");
        assert!(
            first_fn_body(&script).is_lazy(),
            "common function with div/regex/arrow/template must stay lazy"
        );
    }

    #[test]
    fn lazy_preparse_detects_use_strict_after_newline() {
        let src = "function f(a) {\n    \"use strict\";\n    return a + 1;\n}";
        let (script, _) = parse_lazy_script(src).expect("should parse");
        let body = first_fn_body(&script);
        assert!(body.is_lazy());
        assert!(body.strict(), "use strict after newline must be detected");

        // Strict early errors inside lazy body after newline:
        assert!(parse_lazy_script("function f(a, a) {\n    \"use strict\";\n}").is_err());
        assert!(parse_lazy_script("function f(a = 1) {\n    \"use strict\";\n}").is_err());
        assert!(
            parse_lazy_script("function f(x) {\n    \"use strict\";\n    delete x;\n}").is_err()
        );
        assert!(
            parse_lazy_script("function f() {\n    \"use strict\";\n    eval = 1;\n}").is_err()
        );
        assert!(
            parse_lazy_script("function f() {\n    \"use strict\";\n    let let = 1;\n}").is_err()
        );
        // Non-simple params inside an outer strict scope are valid (inherited strictness != own directive):
        assert!(
            parse_lazy_script("\"use strict\"; function assign(t, ...args) { return t; }").is_ok()
        );
        // Own `"use strict"` directive inside non-simple params is an early error even under outer strict:
        assert!(
            parse_lazy_script(
                "\"use strict\"; function assign(t, ...args) { \"use strict\"; return t; }"
            )
            .is_err()
        );
    }

    #[test]
    fn lazy_preparse_early_errors() {
        assert!(parse_lazy_script("function f() { break; }").is_err());
        assert!(parse_lazy_script("function f() { continue; }").is_err());
        assert!(parse_lazy_script("function f() { a: a: while (true) {} }").is_err());
        assert!(parse_lazy_script("function f() { a: { continue a; } }").is_err());
        assert!(parse_lazy_script("function f() { let x = 1; var x = 2; }").is_err());
        assert!(parse_lazy_script("function f(x) { let x = 1; }").is_err());
        assert!(parse_lazy_script("function f(a, b) { return -a ** b; }").is_err());
        assert!(parse_lazy_script("function f(a, b, c) { return a ?? b || c; }").is_err());
    }

    #[test]
    fn iife_heuristic_parses_wrapper_eagerly_and_inner_lazily() {
        let src = r#"
            (function(exports) {
                function helper(x) { return x + 1; }
                exports.helper = helper;
            })({});
        "#;
        let (script, _) = parse_lazy_script(src).expect("should parse");
        let StatementListItem::Statement(stmt) = &script.statements().statements()[0] else {
            panic!("expected Statement");
        };
        let boa_ast::Statement::Expression(Expression::Call(call)) = stmt.as_ref() else {
            panic!("expected IIFE call");
        };
        let Call { .. } = call;
        let Expression::Parenthesized(p) = call.function() else {
            panic!("expected parenthesized function");
        };
        let Expression::FunctionExpression(outer) = p.expression() else {
            panic!("expected FunctionExpression");
        };
        assert!(!outer.body().is_lazy(), "outer IIFE wrapper must be eager");
        let StatementListItem::Declaration(decl) = &outer.body().statements()[0] else {
            panic!("expected inner Declaration");
        };
        let Declaration::FunctionDeclaration(inner) = decl.as_ref() else {
            panic!("expected inner FunctionDeclaration");
        };
        assert!(inner.body().is_lazy(), "inner function must be lazy");
    }

    #[test]
    fn lazy_preparse_bails_out_cleanly_on_eval_with_class() {
        for src in [
            "function f(s) { return eval(s); }",
            "function f(o) { with (o) { return x; } }",
            "function f() { class C {} return C; }",
            "function f(x) { let a; ({ a = 1 } = x); return a; }",
        ] {
            let (script, _) = parse_lazy_script(src).expect("bailout must fall back cleanly");
            assert!(
                !first_fn_body(&script).is_lazy(),
                "expected bailout for: {src}"
            );
        }
    }

    #[test]
    fn lazy_preparse_supports_destructuring_arrows_and_nested_generators() {
        let src = r#"
            function container(items) {
                const a = items.map(([k, v]) => ({ k, v }));
                const b = items.map(({ id, val = 1 }) => id + val);
                const c = (x = 10, y = 20) => x + y;
                const d = ({ notAnArrow: 1 });
                function* gen(xs) {
                    for (const x of xs) {
                        yield x * 2;
                    }
                    yield* [10, 20];
                }
                return [a, b, c(), d, [...gen([1, 2])]];
            }
        "#;
        let (script, _) = parse_lazy_script(src).expect("should parse cleanly");
        assert!(
            first_fn_body(&script).is_lazy(),
            "destructuring/default arrows and nested generators must stay lazy"
        );
        // Generator early error: `yield` is not a valid binding identifier inside `function*`.
        assert!(
            parse_lazy_script("function outer() { function* g() { let yield = 1; } }").is_err()
        );
    }
}
