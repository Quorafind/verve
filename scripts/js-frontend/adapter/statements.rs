use super::*;
use b::Statement as St;
use b::declaration::{Binding, LexicalDeclaration, VarDeclaration, Variable, VariableList};
use b::expression::literal::Literal;
use b::expression::operator::assign::AssignTarget;
use b::statement::{
    self as s,
    iteration::{ForLoopInitializer as Init, IterableLoopInitializer as Left},
};
use o::{Statement as Node, VariableDeclarationKind as Kind};

impl Lower<'_> {
    pub(super) fn list(
        &mut self,
        directives: &[o::Directive],
        body: &[o::Statement],
        end: u32,
        strict: bool,
    ) -> L<b::StatementList> {
        let mut items = Vec::with_capacity(directives.len() + body.len());
        // Oxc 把指令序言单独存放，Boa 还需要其表达式的求值结果。
        for directive in directives {
            let value = self.string(&directive.expression)?;
            let literal = Literal::new(value, self.span(directive.expression.span));
            items.push(St::Expression(b::Expression::Literal(literal)).into());
        }
        for stmt in body {
            items.push(self.item(stmt)?);
        }
        Ok(b::StatementList::new(items, self.linear(end), strict))
    }

    pub(super) fn item(&mut self, node: &o::Statement) -> L<b::StatementListItem> {
        match node {
            Node::VariableDeclaration(decl) => self.var_item(decl),
            Node::FunctionDeclaration(f) => Ok(self.function_decl(f, false)?.into()),
            Node::ClassDeclaration(c) => Ok(self.class_decl(c, false)?.into()),
            _ => Ok(self.statement(node)?.into()),
        }
    }

    pub(super) fn var_item(&mut self, decl: &o::VariableDeclaration) -> L<b::StatementListItem> {
        if decl.kind == Kind::Var {
            Ok(St::Var(VarDeclaration(self.var_list(decl)?)).into())
        } else {
            Ok(b::Declaration::Lexical(self.lexical_decl(decl)?).into())
        }
    }

    fn lexical_decl(&mut self, decl: &o::VariableDeclaration) -> L<LexicalDeclaration> {
        match decl.kind {
            Kind::Let => Ok(LexicalDeclaration::Let(self.var_list(decl)?)),
            Kind::Const => Ok(LexicalDeclaration::Const(self.var_list(decl)?)),
            _ => Err(self.error(decl.span, "不支持的词法声明")),
        }
    }

    pub(super) fn var_list(&mut self, decl: &o::VariableDeclaration) -> L<VariableList> {
        let vars = decl
            .declarations
            .iter()
            .map(|d| self.variable(d))
            .collect::<L<Vec<_>>>()?;
        VariableList::new(vars.into_boxed_slice())
            .ok_or_else(|| self.error(decl.span, "变量列表为空"))
    }

    fn variable(&mut self, decl: &o::VariableDeclarator) -> L<Variable> {
        let binding = self.binding(&decl.id)?;
        let mut init = decl.init.as_ref().map(|e| self.expr(e)).transpose()?;
        Ok(match binding {
            Binding::Identifier(id) => {
                if let Some(value) = &mut init {
                    value.set_anonymous_function_definition_name(&id);
                }
                Variable::from_identifier(id, init)
            }
            Binding::Pattern(p) => Variable::from_pattern(p, init),
        })
    }

    fn statement_block(&mut self, block: &o::BlockStatement) -> L<s::Block> {
        Ok(self.list(&[], &block.body, block.span.end, false)?.into())
    }

    fn loop_init(&mut self, init: &o::ForStatementInit) -> L<Init> {
        if let o::ForStatementInit::VariableDeclaration(d) = init {
            return if d.kind == Kind::Var {
                Ok(VarDeclaration(self.var_list(d)?).into())
            } else {
                Ok(self.lexical_decl(d)?.into())
            };
        }
        let expr = init
            .as_expression()
            .ok_or_else(|| self.error(init.span(), "for 初始化表达式"))?;
        Ok(Init::Expression(self.expr(expr)?))
    }

    fn loop_left(&mut self, left: &o::ForStatementLeft) -> L<Left> {
        if let o::ForStatementLeft::VariableDeclaration(d) = left {
            let [decl] = d.declarations.as_slice() else {
                return Err(self.error(d.span, "迭代循环必须只有一个声明"));
            };
            return match d.kind {
                Kind::Var => Ok(Left::Var(self.variable(decl)?)),
                Kind::Let if decl.init.is_none() => Ok(Left::Let(self.binding(&decl.id)?)),
                Kind::Const if decl.init.is_none() => Ok(Left::Const(self.binding(&decl.id)?)),
                _ => Err(self.error(d.span, "不支持的迭代循环声明")),
            };
        }
        let target = left
            .as_assignment_target()
            .ok_or_else(|| self.error(left.span(), "迭代循环赋值目标"))?;
        Ok(match self.target(target)? {
            AssignTarget::Identifier(id) => Left::Identifier(id),
            AssignTarget::Access(a) => Left::Access(a),
            AssignTarget::Pattern(p) => Left::Pattern(p),
        })
    }

    fn try_stmt(&mut self, node: &o::TryStatement) -> L<St> {
        let block = self.statement_block(&node.block)?;
        let catch = if let Some(h) = &node.handler {
            let binding = h
                .param
                .as_ref()
                .map(|p| self.binding(&p.pattern))
                .transpose()?;
            Some(s::Catch::new(binding, self.statement_block(&h.body)?))
        } else {
            None
        };
        let finally = node
            .finalizer
            .as_ref()
            .map(|f| self.statement_block(f))
            .transpose()?;
        let handler = match (catch, finally) {
            (Some(c), Some(f)) => s::ErrorHandler::Full(c, f.into()),
            (Some(c), None) => s::ErrorHandler::Catch(c),
            (None, Some(f)) => s::ErrorHandler::Finally(f.into()),
            _ => return Err(self.error(node.span, "try 缺少 catch 或 finally")),
        };
        Ok(s::Try::new(block, handler).into())
    }

    fn switch_stmt(&mut self, node: &o::SwitchStatement) -> L<St> {
        let value = self.expr(&node.discriminant)?;
        let mut cases = Vec::with_capacity(node.cases.len());
        for case in &node.cases {
            let test = case.test.as_ref().map(|e| self.expr(e)).transpose()?;
            let body = self.list(&[], &case.consequent, case.span.end, false)?;
            cases.push(match test {
                Some(condition) => s::Case::new(condition, body),
                None => s::Case::default(body),
            });
        }
        Ok(s::Switch::new(value, cases.into_boxed_slice()).into())
    }

    fn branch(&mut self, stmt: &o::Statement) -> L<St> {
        // Annex B 允许非严格模式下 if 的单个分支直接声明函数。
        if matches!(stmt, Node::FunctionDeclaration(_)) && !self.strict && cfg!(feature = "annex-b")
        {
            let list =
                b::StatementList::new(vec![self.item(stmt)?], self.linear(stmt.span().end), false);
            Ok(St::Block(list.into()))
        } else {
            self.statement(stmt)
        }
    }

    pub(super) fn statement(&mut self, node: &o::Statement) -> L<St> {
        Ok(match node {
            Node::BlockStatement(n) => St::Block(self.statement_block(n)?),
            Node::VariableDeclaration(n) if n.kind == Kind::Var => {
                St::Var(VarDeclaration(self.var_list(n)?))
            }
            Node::ExpressionStatement(n) => St::Expression(self.expr(&n.expression)?),
            Node::EmptyStatement(_) => St::Empty,
            Node::DebuggerStatement(_) => St::Debugger,
            Node::BreakStatement(n) => St::Break(s::Break::new(
                n.label.as_ref().map(|l| self.sym(l.name.as_str())),
            )),
            Node::ContinueStatement(n) => St::Continue(s::Continue::new(
                n.label.as_ref().map(|l| self.sym(l.name.as_str())),
            )),
            Node::ReturnStatement(n) => St::Return(s::Return::new(
                n.argument.as_ref().map(|e| self.expr(e)).transpose()?,
            )),
            Node::ThrowStatement(n) => St::Throw(s::Throw::new(self.expr(&n.argument)?)),
            Node::WithStatement(n) => St::With(s::With::new(
                self.expr(&n.object)?,
                self.statement(&n.body)?,
            )),
            Node::IfStatement(n) => St::If(s::If::new(
                self.expr(&n.test)?,
                self.branch(&n.consequent)?,
                n.alternate.as_ref().map(|a| self.branch(a)).transpose()?,
            )),
            Node::DoWhileStatement(n) => St::DoWhileLoop(s::DoWhileLoop::new(
                self.statement(&n.body)?,
                self.expr(&n.test)?,
            )),
            Node::WhileStatement(n) => St::WhileLoop(s::WhileLoop::new(
                self.expr(&n.test)?,
                self.statement(&n.body)?,
            )),
            Node::ForStatement(n) => St::ForLoop(s::ForLoop::new(
                n.init.as_ref().map(|i| self.loop_init(i)).transpose()?,
                n.test.as_ref().map(|e| self.expr(e)).transpose()?,
                n.update.as_ref().map(|e| self.expr(e)).transpose()?,
                self.statement(&n.body)?,
            )),
            Node::ForInStatement(n) => s::ForInLoop::new(
                self.loop_left(&n.left)?,
                self.expr(&n.right)?,
                self.statement(&n.body)?,
            )
            .into(),
            Node::ForOfStatement(n) => s::ForOfLoop::new(
                self.loop_left(&n.left)?,
                self.expr(&n.right)?,
                self.statement(&n.body)?,
                n.r#await,
            )
            .into(),
            Node::SwitchStatement(n) => self.switch_stmt(n)?,
            Node::TryStatement(n) => self.try_stmt(n)?,
            Node::LabeledStatement(n) => {
                let label = self.sym(n.label.name.as_str());
                let body = match &n.body {
                    Node::FunctionDeclaration(f) if !self.strict && cfg!(feature = "annex-b") => {
                        let b::Declaration::FunctionDeclaration(decl) =
                            self.function_decl(f, false)?
                        else {
                            return Err(self.error(f.span, "标签后只允许普通函数声明"));
                        };
                        s::LabelledItem::FunctionDeclaration(decl)
                    }
                    stmt => s::LabelledItem::Statement(self.statement(stmt)?),
                };
                St::Labelled(s::Labelled::new(body, label))
            }
            _ => return Err(self.error(node.span(), "不支持的语句或声明位置")),
        })
    }
}
