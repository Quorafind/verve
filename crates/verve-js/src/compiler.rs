//! 从 Oxc 的绑定信息生成只读字节码。符号 ID 区分同名变量，无需运行时查找名字。

mod expression;

use std::collections::HashMap;

use oxc_allocator::Allocator;
use oxc_ast::ast::{self as js, Expression, Statement};
use oxc_parser::Parser;
use oxc_semantic::{Scoping, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType};

use crate::bytecode::{Function, Key, Op, Reg};
use crate::{Error, MAX_SOURCE_BYTES, Program, Value};

type Result<T> = std::result::Result<T, Error>;

fn unsupported(node: &impl GetSpan, feature: &'static str) -> Error {
    Error::Unsupported {
        offset: node.span().start,
        feature,
    }
}

pub(crate) fn compile(source: &str) -> Result<Program> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Error::Limit("源码字节数"));
    }
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, source, SourceType::script()).parse();
    if let Some(error) = parsed.diagnostics.first() {
        return Err(Error::Syntax(error.to_string()));
    }
    if parsed.panicked {
        return Err(Error::Syntax("解析未完成".into()));
    }
    let script = parsed.program;
    let analysis = SemanticBuilder::new_compiler().build(&script);
    if let Some(error) = analysis.diagnostics.first() {
        return Err(Error::Syntax(error.to_string()));
    }
    // 严格模式的早期错误由 Oxc 报告。只有末尾表达式覆盖指令字符串时，
    // 才能保证不需要向宿主返回尚未实现的字符串值。
    for directive in &script.directives {
        if !directive.is_use_strict()
            || !matches!(script.body.last(), Some(Statement::ExpressionStatement(_)))
        {
            return Err(unsupported(directive, "此脚本指令序言"));
        }
    }
    let mut unit = Unit {
        scope: analysis.semantic.scoping(),
        targets: HashMap::new(),
        keys: HashMap::new(),
        shapes: Vec::new(),
    };

    // 先登记所有顶层函数，支持声明前调用和相互递归。拒绝重定义和动态替换。
    let mut declarations = Vec::new();
    for statement in &script.body {
        if let Statement::FunctionDeclaration(function) = statement {
            let Some(id) = &function.id else {
                return Err(unsupported(statement, "匿名函数声明"));
            };
            check_binding(id)?;
            let index = (declarations.len() + 1) as u16;
            if unit.targets.insert(id.symbol_id(), index).is_some() {
                return Err(unsupported(statement, "重复的函数声明"));
            }
            declarations.push(function);
        }
    }
    let mut functions = Vec::with_capacity(declarations.len() + 1);
    functions.push(Builder::new(&mut unit).script(&script.body)?);
    for function in declarations {
        functions.push(Builder::new(&mut unit).function(function)?);
    }
    Ok(Program {
        functions,
        shapes: unit.shapes,
    })
}

fn check_binding(id: &js::BindingIdentifier<'_>) -> Result<()> {
    if matches!(
        id.name.as_str(),
        "NaN" | "Infinity" | "undefined" | "arguments" | "eval"
    ) {
        return Err(unsupported(id, "覆盖特殊绑定"));
    }
    Ok(())
}

struct Unit<'s> {
    scope: &'s Scoping,
    targets: HashMap<SymbolId, u16>,
    keys: HashMap<String, Key>,
    shapes: Vec<Vec<Key>>,
}

struct Builder<'u, 's> {
    unit: &'u mut Unit<'s>,
    output: Function,
    locals: HashMap<SymbolId, Reg>,
    next: Reg,
}

impl<'u, 's> Builder<'u, 's> {
    fn new(unit: &'u mut Unit<'s>) -> Self {
        Self {
            unit,
            output: Function::default(),
            locals: HashMap::new(),
            next: 0,
        }
    }

    fn script(mut self, body: &[Statement<'_>]) -> Result<Function> {
        let result = self.reserve(1)?;
        // 新帧初值为 undefined。声明和空语句保留上一条非空完成值。
        for statement in body {
            if !matches!(statement, Statement::FunctionDeclaration(_)) {
                self.statement(statement, result)?;
            }
        }
        self.emit(Op::Return(result));
        Ok(self.output)
    }

    fn function(mut self, function: &js::Function<'_>) -> Result<Function> {
        if function.generator || function.r#async || function.params.rest.is_some() {
            return Err(unsupported(function, "生成器、异步函数或剩余参数"));
        }
        let body = function
            .body
            .as_ref()
            .ok_or_else(|| unsupported(function, "无函数体声明"))?;
        if let Some(directive) = body.directives.iter().find(|d| !d.is_use_strict()) {
            return Err(unsupported(directive, "此函数指令序言"));
        }
        for parameter in &function.params.items {
            let js::BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
                return Err(unsupported(parameter, "参数解构"));
            };
            check_binding(id)?;
            let reg = self.reserve(1)?;
            if parameter.initializer.is_some() || self.locals.insert(id.symbol_id(), reg).is_some()
            {
                return Err(unsupported(parameter, "默认参数或重复参数"));
            }
        }
        self.output.params = self.next;
        let result = self.reserve(1)?;
        for statement in &body.statements {
            self.statement(statement, result)?;
        }
        // 函数自然结束与脚本不同，丢弃最后一条语句的值。
        self.load(result, Value::Undefined)?;
        self.emit(Op::Return(result));
        Ok(self.output)
    }

    fn statement(&mut self, statement: &Statement<'_>, result: Reg) -> Result<()> {
        match statement {
            Statement::EmptyStatement(_) => {}
            Statement::VariableDeclaration(decl) => self.declare(decl)?,
            Statement::ExpressionStatement(expr) => self.expression(&expr.expression, result)?,
            Statement::BlockStatement(block) => {
                let start = self.next;
                for stmt in &block.body {
                    self.statement(stmt, result)?;
                }
                self.next = start;
            }
            Statement::ReturnStatement(ret) => {
                self.initializer(ret.argument.as_ref(), result)?;
                self.emit(Op::Return(result));
            }
            Statement::IfStatement(branch) => {
                self.load(result, Value::Undefined)?;
                let skip = self.condition(&branch.test)?;
                self.statement(&branch.consequent, result)?;
                if let Some(other) = &branch.alternate {
                    let done = self.emit(Op::Jump(0));
                    self.patch(skip);
                    self.statement(other, result)?;
                    self.patch(done);
                } else {
                    self.patch(skip);
                }
            }
            Statement::WhileStatement(stmt) => {
                self.iteration(Some(&stmt.test), &stmt.body, None, result)?;
            }
            Statement::ForStatement(stmt) => {
                let start = self.next;
                if let Some(init) = &stmt.init {
                    if let js::ForStatementInit::VariableDeclaration(decl) = init {
                        self.declare(decl)?;
                    } else if let Some(expr) = init.as_expression() {
                        self.discard(expr)?;
                    } else {
                        return Err(unsupported(init, "此循环初始化方式"));
                    }
                }
                self.iteration(stmt.test.as_ref(), &stmt.body, stmt.update.as_ref(), result)?;
                self.next = start;
            }
            _ => return Err(unsupported(statement, "此语句")),
        }
        Ok(())
    }

    fn declare(&mut self, decl: &js::VariableDeclaration<'_>) -> Result<()> {
        use js::VariableDeclarationKind::{Const, Let};
        if !matches!(decl.kind, Let | Const) {
            return Err(unsupported(decl, "此声明方式"));
        }
        for binding in &decl.declarations {
            let js::BindingPattern::BindingIdentifier(id) = &binding.id else {
                return Err(unsupported(binding, "解构声明"));
            };
            check_binding(id)?;
            let reg = self.reserve(1)?;
            // 初始化完成前不开放该绑定，避免把暂时性死区误读成 undefined。
            self.initializer(binding.init.as_ref(), reg)?;
            self.locals.insert(id.symbol_id(), reg);
        }
        Ok(())
    }

    fn iteration(
        &mut self,
        test: Option<&Expression<'_>>,
        body: &Statement<'_>,
        update: Option<&Expression<'_>>,
        result: Reg,
    ) -> Result<()> {
        self.load(result, Value::Undefined)?;
        let start = self.output.code.len() as u32;
        let exit = test.map(|test| self.condition(test)).transpose()?;
        self.statement(body, result)?;
        if let Some(update) = update {
            self.discard(update)?;
        }
        self.emit(Op::Jump(start));
        if let Some(exit) = exit {
            self.patch(exit);
        }
        Ok(())
    }

    fn condition(&mut self, expr: &Expression<'_>) -> Result<usize> {
        let start = self.reserve(1)?;
        self.expression(expr, start)?;
        self.next = start;
        Ok(self.emit(Op::JumpIfFalse(start, 0)))
    }

    fn discard(&mut self, expr: &Expression<'_>) -> Result<()> {
        let start = self.reserve(1)?;
        self.expression(expr, start)?;
        self.next = start;
        Ok(())
    }

    fn initializer(&mut self, expr: Option<&Expression<'_>>, dst: Reg) -> Result<()> {
        match expr {
            Some(expr) => self.expression(expr, dst),
            None => self.load(dst, Value::Undefined),
        }
    }

    fn reserve(&mut self, count: u16) -> Result<Reg> {
        let first = self.next;
        self.next = self
            .next
            .checked_add(count)
            .ok_or(Error::Limit("寄存器数"))?;
        self.output.registers = self.output.registers.max(self.next);
        Ok(first)
    }

    fn load(&mut self, dst: Reg, value: Value) -> Result<()> {
        let index =
            u16::try_from(self.output.constants.len()).map_err(|_| Error::Limit("常量数"))?;
        self.output.constants.push(value);
        self.emit(Op::Load(dst, index));
        Ok(())
    }

    fn emit(&mut self, op: Op) -> usize {
        let index = self.output.code.len();
        self.output.code.push(op);
        index
    }

    fn patch(&mut self, index: usize) {
        let end = self.output.code.len() as u32;
        match &mut self.output.code[index] {
            Op::Jump(target) | Op::JumpIfFalse(_, target) => *target = end,
            _ => unreachable!("只回填跳转指令"),
        }
    }
}
