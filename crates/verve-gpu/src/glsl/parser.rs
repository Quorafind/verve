//! Recursive-descent parser for preprocessed GLSL ES 1.00 / 3.00 shaders.

use std::collections::HashSet;

use super::ast::*;
use super::lexer::Token;

/// Parses a preprocessed GLSL ES token stream into a [`TranslationUnit`].
pub fn parse(tokens: &[Token], version: u32) -> Result<TranslationUnit, String> {
    let mut p = Parser {
        tokens,
        pos: 0,
        structs: HashSet::new(),
    };
    let mut items = Vec::new();
    while !p.is_eof() {
        if p.eat(&Token::Semi) {
            continue;
        }
        p.parse_top_item(&mut items)?;
    }
    Ok(TranslationUnit { version, items })
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    structs: HashSet<String>,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::Eof)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        self.tokens.get(self.pos + offset).unwrap_or(&Token::Eof)
    }

    fn is_eof(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn bump(&mut self) -> Token {
        let tok = self.peek().clone();
        if !matches!(tok, Token::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &Token) -> bool {
        if self.peek() == expected {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<(), String> {
        if self.eat(expected) {
            Ok(())
        } else {
            Err(format!("Expected {expected:?}, got {:?}", self.peek()))
        }
    }

    fn peek_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Ident(s) if s == kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.peek_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        match self.bump() {
            Token::Ident(s) => Ok(s),
            other => Err(format!("Expected identifier, got {other:?}")),
        }
    }

    fn is_type_name(&self, name: &str) -> bool {
        is_builtin_type(name) || self.structs.contains(name)
    }

    // ─── Top-level declarations ─────────────────────────────────────────────────────────────

    fn parse_top_item(&mut self, out: &mut Vec<TopItem>) -> Result<(), String> {
        if self.eat_kw("precision") {
            while !self.is_eof() && !self.eat(&Token::Semi) {
                self.bump();
            }
            out.push(TopItem::Precision);
            return Ok(());
        }
        if self.eat_kw("invariant") {
            // `invariant gl_Position;` or `invariant out ...`
            if self.peek_at(1) == &Token::Semi {
                self.bump();
                self.bump();
                return Ok(());
            }
        }
        let quals = self.parse_qualifiers()?;
        if self.eat_kw("struct") {
            let def = self.parse_struct_def()?;
            let sname = def.name.clone();
            out.push(TopItem::StructDef(def));
            if self.eat(&Token::Semi) {
                return Ok(());
            }
            let ty = TypeSpec {
                name: sname,
                array_size: None,
            };
            let decls = self.parse_declarators()?;
            self.expect(&Token::Semi)?;
            out.push(TopItem::GlobalVar(VarDecl {
                quals,
                ty,
                declarators: decls,
            }));
            return Ok(());
        }
        // Interface block: `layout(...) uniform BlockName { ... } instance?;`
        if matches!(self.peek(), Token::Ident(name) if !self.is_type_name(name))
            && self.peek_at(1) == &Token::LBrace
        {
            let block = self.parse_interface_block(quals)?;
            out.push(TopItem::InterfaceBlock(block));
            return Ok(());
        }
        let ty = self.parse_type_spec()?;
        // Bare `layout(...) in;` or `out;` (e.g. layout qualifiers with no name)
        if self.eat(&Token::Semi) {
            return Ok(());
        }
        let name = self.expect_ident()?;
        if self.peek() == &Token::LParen {
            let func = self.parse_function(ty, name)?;
            out.push(TopItem::Function(func));
            return Ok(());
        }
        let decls = self.parse_declarators_after_first(name)?;
        self.expect(&Token::Semi)?;
        out.push(TopItem::GlobalVar(VarDecl {
            quals,
            ty,
            declarators: decls,
        }));
        Ok(())
    }

    fn parse_qualifiers(&mut self) -> Result<Qualifiers, String> {
        let mut q = Qualifiers::default();
        loop {
            if self.eat_kw("layout") {
                self.parse_layout(&mut q.layout)?;
            } else if self.eat_kw("const") {
                q.storage = StorageQual::Const;
            } else if self.eat_kw("in") {
                q.storage = StorageQual::In;
            } else if self.eat_kw("out") {
                q.storage = StorageQual::Out;
            } else if self.eat_kw("inout") {
                q.storage = StorageQual::InOut;
            } else if self.eat_kw("uniform") {
                q.storage = StorageQual::Uniform;
            } else if self.eat_kw("attribute") {
                q.storage = StorageQual::Attribute;
            } else if self.eat_kw("varying") {
                q.storage = StorageQual::Varying;
            } else if self.eat_kw("flat") {
                q.interp = InterpQual::Flat;
            } else if self.eat_kw("smooth")
                || self.eat_kw("centroid")
                || self.eat_kw("invariant")
                || self.eat_kw("highp")
                || self.eat_kw("mediump")
                || self.eat_kw("lowp")
            {
                // Accepted and normalized.
            } else {
                break;
            }
        }
        Ok(q)
    }

    fn parse_layout(&mut self, layout: &mut LayoutQual) -> Result<(), String> {
        self.expect(&Token::LParen)?;
        while !self.is_eof() && self.peek() != &Token::RParen {
            let key = self.expect_ident()?;
            let val = if self.eat(&Token::Assign) {
                let expr = self.parse_conditional()?;
                eval_small_const(&expr)
            } else {
                None
            };
            match key.as_str() {
                "location" => layout.location = val.map(|v| v as u32),
                "binding" => layout.binding = val.map(|v| v as u32),
                "std140" => layout.std140 = true,
                _ => {}
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)
    }

    fn parse_struct_def(&mut self) -> Result<StructDef, String> {
        let name = if matches!(self.peek(), Token::Ident(_)) {
            self.expect_ident()?
        } else {
            format!("_anon_struct_{}", self.pos)
        };
        let fields = self.parse_field_list()?;
        self.structs.insert(name.clone());
        Ok(StructDef { name, fields })
    }

    fn parse_interface_block(&mut self, quals: Qualifiers) -> Result<InterfaceBlock, String> {
        let block_name = self.expect_ident()?;
        let fields = self.parse_field_list()?;
        let instance_name = if matches!(self.peek(), Token::Ident(_)) {
            let name = self.expect_ident()?;
            if self.eat(&Token::LBracket) {
                let _ = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
            }
            Some(name)
        } else {
            None
        };
        self.expect(&Token::Semi)?;
        Ok(InterfaceBlock {
            quals,
            block_name,
            fields,
            instance_name,
        })
    }

    fn parse_field_list(&mut self) -> Result<Vec<StructField>, String> {
        self.expect(&Token::LBrace)?;
        let mut fields = Vec::new();
        while !self.is_eof() && self.peek() != &Token::RBrace {
            let _ = self.parse_qualifiers()?;
            let base_ty = self.parse_type_spec()?;
            loop {
                let name = self.expect_ident()?;
                let arr = self.parse_opt_array_size()?;
                let ty = TypeSpec {
                    name: base_ty.name.clone(),
                    array_size: arr.or_else(|| base_ty.array_size.clone()),
                };
                fields.push(StructField { ty, name });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::Semi)?;
        }
        self.expect(&Token::RBrace)?;
        Ok(fields)
    }

    fn parse_type_spec(&mut self) -> Result<TypeSpec, String> {
        while self.eat_kw("highp") || self.eat_kw("mediump") || self.eat_kw("lowp") {}
        let name = self.expect_ident()?;
        let array_size = self.parse_opt_array_size()?;
        Ok(TypeSpec { name, array_size })
    }

    fn parse_opt_array_size(&mut self) -> Result<Option<Box<Expr>>, String> {
        if !self.eat(&Token::LBracket) {
            return Ok(None);
        }
        if self.eat(&Token::RBracket) {
            return Ok(Some(Box::new(Expr::Int(0, false))));
        }
        let expr = self.parse_expr()?;
        self.expect(&Token::RBracket)?;
        Ok(Some(Box::new(expr)))
    }

    fn parse_declarators(&mut self) -> Result<Vec<Declarator>, String> {
        let first = self.expect_ident()?;
        self.parse_declarators_after_first(first)
    }

    fn parse_declarators_after_first(&mut self, first: String) -> Result<Vec<Declarator>, String> {
        let mut out = Vec::new();
        let mut name = first;
        loop {
            let array_size = self.parse_opt_array_size()?;
            let init = if self.eat(&Token::Assign) {
                Some(self.parse_assignment()?)
            } else {
                None
            };
            out.push(Declarator {
                name,
                array_size,
                init,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
            name = self.expect_ident()?;
        }
        Ok(out)
    }

    fn parse_function(&mut self, ret_ty: TypeSpec, name: String) -> Result<FunctionDecl, String> {
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        if self.peek() != &Token::RParen {
            loop {
                let q = self.parse_qualifiers()?;
                let base_ty = self.parse_type_spec()?;
                if base_ty.name == "void" && self.peek() == &Token::RParen {
                    break;
                }
                let pname = if matches!(self.peek(), Token::Ident(_)) {
                    self.expect_ident()?
                } else {
                    format!("_arg{}", params.len())
                };
                let arr = self.parse_opt_array_size()?;
                let ty = TypeSpec {
                    name: base_ty.name,
                    array_size: arr.or(base_ty.array_size),
                };
                params.push(Param {
                    qual: q.storage,
                    ty,
                    name: pname,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        let body = if self.eat(&Token::Semi) {
            None
        } else {
            Some(self.parse_block_stmts()?)
        };
        Ok(FunctionDecl {
            ret_ty,
            name,
            params,
            body,
        })
    }

    // ─── Statements ─────────────────────────────────────────────────────────────────────────

    fn parse_block_stmts(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&Token::LBrace)?;
        let mut stmts = Vec::new();
        while !self.is_eof() && self.peek() != &Token::RBrace {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&Token::RBrace)?;
        Ok(stmts)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        if self.eat(&Token::Semi) {
            return Ok(Stmt::Empty);
        }
        if self.peek() == &Token::LBrace {
            return Ok(Stmt::Block(self.parse_block_stmts()?));
        }
        if self.eat_kw("if") {
            return self.parse_if();
        }
        if self.eat_kw("for") {
            return self.parse_for();
        }
        if self.eat_kw("while") {
            self.expect(&Token::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            let body = self.parse_stmt()?;
            return Ok(Stmt::While {
                cond,
                body: Box::new(body),
            });
        }
        if self.eat_kw("do") {
            let body = self.parse_stmt()?;
            if !self.eat_kw("while") {
                return Err("Expected 'while' after 'do' body".into());
            }
            self.expect(&Token::LParen)?;
            let cond = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            self.expect(&Token::Semi)?;
            return Ok(Stmt::DoWhile {
                body: Box::new(body),
                cond,
            });
        }
        if self.eat_kw("switch") {
            return self.parse_switch();
        }
        if self.eat_kw("break") {
            self.expect(&Token::Semi)?;
            return Ok(Stmt::Break);
        }
        if self.eat_kw("continue") {
            self.expect(&Token::Semi)?;
            return Ok(Stmt::Continue);
        }
        if self.eat_kw("discard") {
            self.expect(&Token::Semi)?;
            return Ok(Stmt::Discard);
        }
        if self.eat_kw("return") {
            let val = if self.peek() == &Token::Semi {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(&Token::Semi)?;
            return Ok(Stmt::Return(val));
        }
        if self.looks_like_var_decl() {
            let decl = self.parse_local_var()?;
            self.expect(&Token::Semi)?;
            return Ok(Stmt::Var(decl));
        }
        let expr = self.parse_expr()?;
        self.expect(&Token::Semi)?;
        Ok(Stmt::Expr(expr))
    }

    fn parse_if(&mut self) -> Result<Stmt, String> {
        self.expect(&Token::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        let then_br = Box::new(self.parse_stmt()?);
        let else_br = if self.eat_kw("else") {
            Some(Box::new(self.parse_stmt()?))
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_br,
            else_br,
        })
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.expect(&Token::LParen)?;
        let init = if self.eat(&Token::Semi) {
            None
        } else if self.looks_like_var_decl() {
            let decl = self.parse_local_var()?;
            self.expect(&Token::Semi)?;
            Some(Box::new(Stmt::Var(decl)))
        } else {
            let expr = self.parse_expr()?;
            self.expect(&Token::Semi)?;
            Some(Box::new(Stmt::Expr(expr)))
        };
        let cond = if self.peek() == &Token::Semi {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Token::Semi)?;
        let step = if self.peek() == &Token::RParen {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Token::RParen)?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::For {
            init,
            cond,
            step,
            body,
        })
    }

    fn parse_switch(&mut self) -> Result<Stmt, String> {
        self.expect(&Token::LParen)?;
        let expr = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.expect(&Token::LBrace)?;
        let mut cases = Vec::new();
        while !self.is_eof() && self.peek() != &Token::RBrace {
            let label = if self.eat_kw("case") {
                let e = self.parse_conditional()?;
                self.expect(&Token::Colon)?;
                Some(e)
            } else if self.eat_kw("default") {
                self.expect(&Token::Colon)?;
                None
            } else {
                return Err(format!(
                    "Expected 'case' or 'default', got {:?}",
                    self.peek()
                ));
            };
            let mut stmts = Vec::new();
            while !self.is_eof()
                && self.peek() != &Token::RBrace
                && !self.peek_kw("case")
                && !self.peek_kw("default")
            {
                stmts.push(self.parse_stmt()?);
            }
            cases.push(SwitchCase { label, stmts });
        }
        self.expect(&Token::RBrace)?;
        Ok(Stmt::Switch { expr, cases })
    }

    fn looks_like_var_decl(&self) -> bool {
        let mut i = 0;
        while let Token::Ident(s) = self.peek_at(i) {
            if matches!(s.as_str(), "const" | "highp" | "mediump" | "lowp") {
                i += 1;
                continue;
            }
            if !self.is_type_name(s) {
                return false;
            }
            i += 1;
            // Optional array brackets on type (`float[4] a`).
            if self.peek_at(i) == &Token::LBracket {
                let mut depth = 0usize;
                while !matches!(self.peek_at(i), Token::Eof) {
                    if self.peek_at(i) == &Token::LBracket {
                        depth += 1;
                    } else if self.peek_at(i) == &Token::RBracket {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    i += 1;
                }
            }
            return matches!(self.peek_at(i), Token::Ident(_));
        }
        false
    }

    fn parse_local_var(&mut self) -> Result<VarDecl, String> {
        let quals = self.parse_qualifiers()?;
        let ty = self.parse_type_spec()?;
        let declarators = self.parse_declarators()?;
        Ok(VarDecl {
            quals,
            ty,
            declarators,
        })
    }

    // ─── Expressions ────────────────────────────────────────────────────────────────────────

    fn parse_expr(&mut self) -> Result<Expr, String> {
        let first = self.parse_assignment()?;
        if !self.eat(&Token::Comma) {
            return Ok(first);
        }
        let mut list = vec![first];
        loop {
            list.push(self.parse_assignment()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Expr::Comma(list))
    }

    fn parse_assignment(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_conditional()?;
        let op = match self.peek() {
            Token::Assign => Some(AssignOp::Assign),
            Token::AddAssign => Some(AssignOp::Add),
            Token::SubAssign => Some(AssignOp::Sub),
            Token::MulAssign => Some(AssignOp::Mul),
            Token::DivAssign => Some(AssignOp::Div),
            Token::RemAssign => Some(AssignOp::Rem),
            Token::ShlAssign => Some(AssignOp::Shl),
            Token::ShrAssign => Some(AssignOp::Shr),
            Token::BitAndAssign => Some(AssignOp::BitAnd),
            Token::BitXorAssign => Some(AssignOp::BitXor),
            Token::BitOrAssign => Some(AssignOp::BitOr),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let rhs = self.parse_assignment()?;
            return Ok(Expr::Assign(op, Box::new(lhs), Box::new(rhs)));
        }
        Ok(lhs)
    }

    fn parse_conditional(&mut self) -> Result<Expr, String> {
        let cond = self.parse_binary(1)?;
        if self.eat(&Token::Question) {
            let then_e = self.parse_expr()?;
            self.expect(&Token::Colon)?;
            let else_e = self.parse_conditional()?;
            return Ok(Expr::Ternary(
                Box::new(cond),
                Box::new(then_e),
                Box::new(else_e),
            ));
        }
        Ok(cond)
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        while let Some((op, prec)) = binary_op(self.peek()) {
            if prec < min_prec {
                break;
            }
            self.bump();
            let rhs = self.parse_binary(prec + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        let op = match self.peek() {
            Token::Plus => Some(UnaryOp::Plus),
            Token::Minus => Some(UnaryOp::Neg),
            Token::Bang => Some(UnaryOp::Not),
            Token::Tilde => Some(UnaryOp::BitNot),
            Token::PlusPlus => Some(UnaryOp::PreInc),
            Token::MinusMinus => Some(UnaryOp::PreDec),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let e = self.parse_unary()?;
            return Ok(Expr::Unary(op, Box::new(e)));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat(&Token::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                expr = Expr::Index(Box::new(expr), Box::new(idx));
            } else if self.eat(&Token::Dot) {
                let field = self.expect_ident()?;
                if field == "length" && self.eat(&Token::LParen) {
                    self.expect(&Token::RParen)?;
                    expr = Expr::Call("__array_length".into(), vec![expr]);
                } else {
                    expr = Expr::Field(Box::new(expr), field);
                }
            } else if self.eat(&Token::PlusPlus) {
                expr = Expr::Unary(UnaryOp::PostInc, Box::new(expr));
            } else if self.eat(&Token::MinusMinus) {
                expr = Expr::Unary(UnaryOp::PostDec, Box::new(expr));
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.bump() {
            Token::Int(v, u) => Ok(Expr::Int(v, u)),
            Token::Float(v) => Ok(Expr::Float(v)),
            Token::LParen => {
                let inner = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Token::Ident(name) => {
                if name == "true" {
                    return Ok(Expr::Bool(true));
                }
                if name == "false" {
                    return Ok(Expr::Bool(false));
                }
                // Array constructor: `float[3](1.0, 2.0, 3.0)` or `vec2[](a, b)`
                if self.is_type_name(&name) && self.peek() == &Token::LBracket {
                    let save = self.pos;
                    if let Ok(size) = self.parse_opt_array_size()
                        && self.peek() == &Token::LParen
                    {
                        let args = self.parse_arg_list()?;
                        return Ok(Expr::ArrayCtor(name, size, args));
                    }
                    self.pos = save;
                }
                if self.peek() == &Token::LParen {
                    let args = self.parse_arg_list()?;
                    return Ok(Expr::Call(name, args));
                }
                Ok(Expr::Ident(name))
            }
            other => Err(format!("Unexpected token {other:?} in expression")),
        }
    }

    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, String> {
        self.expect(&Token::LParen)?;
        let mut args = Vec::new();
        if self.peek() != &Token::RParen {
            loop {
                args.push(self.parse_assignment()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        self.expect(&Token::RParen)?;
        Ok(args)
    }
}

fn binary_op(tok: &Token) -> Option<(BinOp, u8)> {
    Some(match tok {
        Token::OrOr => (BinOp::Or, 1),
        Token::XorXor => (BinOp::Xor, 2),
        Token::AndAnd => (BinOp::And, 3),
        Token::BitOr => (BinOp::BitOr, 4),
        Token::BitXor => (BinOp::BitXor, 5),
        Token::BitAnd => (BinOp::BitAnd, 6),
        Token::Eq => (BinOp::Eq, 7),
        Token::Ne => (BinOp::Ne, 7),
        Token::Lt => (BinOp::Lt, 8),
        Token::Le => (BinOp::Le, 8),
        Token::Gt => (BinOp::Gt, 8),
        Token::Ge => (BinOp::Ge, 8),
        Token::Shl => (BinOp::Shl, 9),
        Token::Shr => (BinOp::Shr, 9),
        Token::Plus => (BinOp::Add, 10),
        Token::Minus => (BinOp::Sub, 10),
        Token::Star => (BinOp::Mul, 11),
        Token::Slash => (BinOp::Div, 11),
        Token::Percent => (BinOp::Rem, 11),
        _ => return None,
    })
}

fn eval_small_const(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Int(v, _) => Some(*v),
        Expr::Unary(UnaryOp::Neg, e) => eval_small_const(e).map(|v| -v),
        Expr::Binary(BinOp::Add, a, b) => Some(eval_small_const(a)? + eval_small_const(b)?),
        Expr::Binary(BinOp::Sub, a, b) => Some(eval_small_const(a)? - eval_small_const(b)?),
        Expr::Binary(BinOp::Mul, a, b) => Some(eval_small_const(a)? * eval_small_const(b)?),
        _ => None,
    }
}

pub fn is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "void"
            | "bool"
            | "int"
            | "uint"
            | "float"
            | "vec2"
            | "vec3"
            | "vec4"
            | "ivec2"
            | "ivec3"
            | "ivec4"
            | "uvec2"
            | "uvec3"
            | "uvec4"
            | "bvec2"
            | "bvec3"
            | "bvec4"
            | "mat2"
            | "mat3"
            | "mat4"
            | "mat2x2"
            | "mat2x3"
            | "mat2x4"
            | "mat3x2"
            | "mat3x3"
            | "mat3x4"
            | "mat4x2"
            | "mat4x3"
            | "mat4x4"
            | "sampler2D"
            | "samplerCube"
            | "sampler3D"
            | "sampler2DArray"
            | "sampler2DShadow"
            | "samplerCubeShadow"
            | "isampler2D"
            | "usampler2D"
            | "isampler3D"
            | "usampler3D"
            | "isampler2DArray"
            | "usampler2DArray"
            | "isamplerCube"
            | "usamplerCube"
    )
}
