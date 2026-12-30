use oxc_ast::ast::{self as js, Expression};
use oxc_semantic::SymbolId;
use oxc_span::GetSpan;

use super::{Builder, Result, unsupported};
use crate::Value;
use crate::bytecode::{Binary, Key, Op, Reg, Unary};

impl Builder<'_, '_> {
    /// dst 是未绑定的临时槽或语句完成值。子表达式结束即可复用其临时槽。
    pub(super) fn expression(&mut self, expr: &Expression<'_>, dst: Reg) -> Result<()> {
        let start = self.next;
        match expr {
            Expression::NumericLiteral(n) => self.load(dst, Value::Number(number(n)?))?,
            Expression::BooleanLiteral(b) => self.load(dst, Value::Boolean(b.value))?,
            Expression::NullLiteral(_) => self.load(dst, Value::Null)?,
            Expression::Identifier(id) => self.read(id, dst)?,
            Expression::ParenthesizedExpression(e) => self.expression(&e.expression, dst)?,
            Expression::UnaryExpression(e) => {
                let op = match e.operator {
                    js::UnaryOperator::UnaryNegation => Unary::Neg,
                    js::UnaryOperator::UnaryPlus => Unary::Plus,
                    js::UnaryOperator::LogicalNot => Unary::Not,
                    _ => return Err(unsupported(expr, "此一元运算")),
                };
                self.expression(&e.argument, dst)?;
                self.emit(Op::Unary(dst, op, dst));
            }
            Expression::BinaryExpression(e) => {
                let op = binary(e.operator, expr)?;
                self.expression(&e.left, dst)?;
                self.combine(dst, op, &e.right)?;
            }
            Expression::ConditionalExpression(e) => {
                let alternate = self.condition(&e.test)?;
                self.expression(&e.consequent, dst)?;
                let done = self.emit(Op::Jump(0));
                self.patch(alternate);
                self.expression(&e.alternate, dst)?;
                self.patch(done);
            }
            Expression::LogicalExpression(e) => {
                self.expression(&e.left, dst)?;
                let branch = self.emit(Op::JumpIfFalse(dst, 0));
                let done = match e.operator {
                    js::LogicalOperator::And => branch,
                    js::LogicalOperator::Or => {
                        let done = self.emit(Op::Jump(0));
                        self.patch(branch);
                        done
                    }
                    _ => return Err(unsupported(expr, "空值合并")),
                };
                self.expression(&e.right, dst)?;
                self.patch(done);
            }
            Expression::AssignmentExpression(e) => self.assign(e, dst)?,
            Expression::UpdateExpression(e) => self.update(e, dst)?,
            Expression::CallExpression(e) => self.call(e, dst)?,
            Expression::ObjectExpression(e) => self.object(e, dst)?,
            Expression::StaticMemberExpression(e) if !e.optional => {
                let key = self.key(&e.property)?;
                self.expression(&e.object, dst)?;
                self.emit(Op::Get {
                    dst,
                    object: dst,
                    key,
                });
            }
            _ => return Err(unsupported(expr, "此表达式")),
        }
        self.next = start;
        Ok(())
    }

    fn symbol(&self, id: &js::IdentifierReference<'_>) -> Option<SymbolId> {
        self.unit.scope.get_reference(id.reference_id()).symbol_id()
    }

    fn read(&mut self, id: &js::IdentifierReference<'_>, dst: Reg) -> Result<()> {
        if let Some(symbol) = self.symbol(id) {
            let src = *self
                .locals
                .get(&symbol)
                .ok_or_else(|| unsupported(id, "捕获、函数值或初始化前读取"))?;
            self.emit(Op::Copy(dst, src));
            return Ok(());
        }
        let value = match id.name.as_str() {
            "undefined" => Value::Undefined,
            "NaN" => Value::Number(f64::NAN),
            "Infinity" => Value::Number(f64::INFINITY),
            _ => return Err(unsupported(id, "此全局变量")),
        };
        self.load(dst, value)
    }

    fn writable(&self, id: &js::IdentifierReference<'_>) -> Result<Reg> {
        self.symbol(id)
            .filter(|&symbol| !self.unit.scope.symbol_flags(symbol).is_const_variable())
            .and_then(|symbol| self.locals.get(&symbol).copied())
            .ok_or_else(|| unsupported(id, "对此绑定赋值"))
    }

    fn combine(&mut self, dst: Reg, op: Binary, rhs: &Expression<'_>) -> Result<()> {
        let right = self.reserve(1)?;
        self.expression(rhs, right)?;
        self.emit(Op::Binary(dst, op, dst, right));
        Ok(())
    }

    fn assign(&mut self, e: &js::AssignmentExpression<'_>, dst: Reg) -> Result<()> {
        let js::AssignmentTarget::AssignmentTargetIdentifier(id) = &e.left else {
            return Err(unsupported(e, "属性写入或解构赋值"));
        };
        let local = self.writable(id)?;
        if e.operator == js::AssignmentOperator::Assign {
            self.expression(&e.right, dst)?;
        } else {
            let op = e
                .operator
                .to_binary_operator()
                .ok_or_else(|| unsupported(e, "逻辑赋值"))?;
            // 右侧可能再次改写左侧变量，必须先保存旧值。
            self.emit(Op::Copy(dst, local));
            self.combine(dst, binary(op, e)?, &e.right)?;
        }
        self.emit(Op::Copy(local, dst));
        Ok(())
    }

    fn update(&mut self, e: &js::UpdateExpression<'_>, dst: Reg) -> Result<()> {
        let js::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &e.argument else {
            return Err(unsupported(e, "属性自增或自减"));
        };
        let local = self.writable(id)?;
        let one = self.reserve(1)?;
        let op = match e.operator {
            js::UpdateOperator::Increment => Binary::Add,
            js::UpdateOperator::Decrement => Binary::Sub,
        };
        self.emit(Op::Unary(dst, Unary::Plus, local));
        self.load(one, Value::Number(1.0))?;
        self.emit(Op::Binary(local, op, dst, one));
        if e.prefix {
            self.emit(Op::Copy(dst, local));
        }
        Ok(())
    }

    fn call(&mut self, e: &js::CallExpression<'_>, dst: Reg) -> Result<()> {
        let function = e
            .callee
            .get_identifier_reference()
            .and_then(|id| self.symbol(id))
            .and_then(|symbol| self.unit.targets.get(&symbol).copied())
            .filter(|_| !e.optional)
            .ok_or_else(|| unsupported(e, "非顶层函数的直接调用"))?;
        let argc = e.arguments.len() as u16;
        let first = self.reserve(argc)?;
        for (index, arg) in e.arguments.iter().enumerate() {
            let expr = arg
                .as_expression()
                .ok_or_else(|| unsupported(arg, "实参展开"))?;
            self.expression(expr, first + index as u16)?;
        }
        self.emit(Op::Call {
            dst,
            function,
            first,
            argc,
        });
        Ok(())
    }

    fn object(&mut self, e: &js::ObjectExpression<'_>, dst: Reg) -> Result<()> {
        let first = self.reserve(e.properties.len() as u16)?;
        let mut keys = Vec::with_capacity(e.properties.len());
        for entry in &e.properties {
            let js::ObjectPropertyKind::ObjectProperty(prop) = entry else {
                return Err(unsupported(entry, "对象展开"));
            };
            let js::PropertyKey::StaticIdentifier(name) = &prop.key else {
                return Err(unsupported(entry, "非标识符键"));
            };
            let key = self.key(name)?;
            if prop.kind != js::PropertyKind::Init
                || prop.method
                || prop.computed
                || keys.contains(&key)
            {
                return Err(unsupported(entry, "方法、访问器、计算属性或重名属性"));
            }
            self.expression(&prop.value, first + keys.len() as u16)?;
            keys.push(key);
        }
        let shape = self.unit.shapes.len() as u16;
        self.unit.shapes.push(keys);
        self.emit(Op::Object { dst, shape, first });
        Ok(())
    }

    fn key(&mut self, id: &js::IdentifierName<'_>) -> Result<Key> {
        let name = id.name.as_str();
        // 暂无原型链，不能把这些继承属性默认为 undefined。
        if matches!(
            name,
            "__proto__"
                | "constructor"
                | "hasOwnProperty"
                | "isPrototypeOf"
                | "propertyIsEnumerable"
                | "toLocaleString"
                | "toString"
                | "valueOf"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        ) {
            return Err(unsupported(id, "Object.prototype 上的键"));
        }
        let next = self.unit.keys.len() as Key;
        Ok(*self.unit.keys.entry(name.to_owned()).or_insert(next))
    }
}

fn number(literal: &js::NumericLiteral<'_>) -> Result<f64> {
    use js::NumberBase;

    // Oxc 0.146 的长非十进制数慢路径逐位做浮点运算，可能在最后一位前舍入。
    // 先用整数完整读入，再转成 JS Number，避免静默丢失低位。
    let radix = match literal.base {
        NumberBase::Float | NumberBase::Decimal => return Ok(literal.value),
        NumberBase::Binary => 2,
        NumberBase::Octal => 8,
        NumberBase::Hex => 16,
    };
    let raw = literal
        .raw
        .ok_or_else(|| unsupported(literal, "缺少原文的数字"))?;
    let digits = match raw.as_bytes().get(1) {
        Some(b'b' | b'B' | b'o' | b'O' | b'x' | b'X') => &raw[2..],
        _ => raw.as_str(),
    };
    u128::from_str_radix(&digits.replace('_', ""), radix)
        .map(|integer| integer as f64)
        .map_err(|_| unsupported(literal, "超过 128 位的非十进制数"))
}

fn binary(op: js::BinaryOperator, expr: &impl GetSpan) -> Result<Binary> {
    use js::BinaryOperator as B;
    Ok(match op {
        B::Addition => Binary::Add,
        B::Subtraction => Binary::Sub,
        B::Multiplication => Binary::Mul,
        B::Division => Binary::Div,
        B::Remainder => Binary::Rem,
        B::BitwiseOR => Binary::BitOr,
        B::BitwiseAnd => Binary::BitAnd,
        B::LessThan => Binary::Lt,
        B::LessEqualThan => Binary::Le,
        B::GreaterThan => Binary::Gt,
        B::GreaterEqualThan => Binary::Ge,
        B::StrictEquality => Binary::StrictEq,
        B::StrictInequality => Binary::StrictNe,
        _ => return Err(unsupported(expr, "此二元运算")),
    })
}
