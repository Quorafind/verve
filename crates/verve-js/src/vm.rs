use std::sync::atomic::Ordering;

use crate::bytecode::{Binary, Function, Key, Op, Reg, Unary};
use crate::{Error, Limits, Program, Value};

const STACK_SLOTS: usize = 1 << 20;

// 对象身份由本轮对象区中的起点确定。复制寄存器只复制引用。
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    Scalar(Value),
    Object { base: usize, shape: u16 },
}

const UNDEFINED: Slot = Slot::Scalar(Value::Undefined);

impl Slot {
    fn object(
        shape: u16,
        fields: &[Slot],
        heap: &mut Vec<Self>,
        limit: usize,
    ) -> Result<Self, Error> {
        let base = heap.len();
        if fields.len().max(1) > limit - base {
            return Err(Error::Limit("对象槽位"));
        }
        if fields.is_empty() {
            // 空对象也要保留独立身份。
            heap.push(UNDEFINED);
        } else {
            heap.extend_from_slice(fields);
        }
        Ok(Self::Object { base, shape })
    }

    fn truthy(self) -> bool {
        match self {
            Self::Scalar(Value::Null | Value::Undefined) => false,
            Self::Scalar(Value::Boolean(b)) => b,
            Self::Scalar(Value::Number(n)) => n != 0.0 && !n.is_nan(),
            Self::Object { .. } => true,
        }
    }

    fn number(self) -> Result<f64, Error> {
        match self {
            Self::Scalar(Value::Number(n)) => Ok(n),
            Self::Scalar(Value::Boolean(b)) => Ok(f64::from(b)),
            Self::Scalar(Value::Null) => Ok(0.0),
            Self::Scalar(Value::Undefined) => Ok(f64::NAN),
            Self::Object { .. } => Err(Error::UnsupportedRuntime("对象转原始值")),
        }
    }

    fn unary(self, op: Unary) -> Result<Self, Error> {
        Ok(Self::Scalar(match op {
            Unary::Neg => Value::Number(-self.number()?),
            Unary::Plus => Value::Number(self.number()?),
            Unary::Not => Value::Boolean(!self.truthy()),
        }))
    }

    fn binary(self, op: Binary, right: Self) -> Result<Self, Error> {
        use Binary::*;
        use Value::{Boolean, Number};

        // 严格比较不触发 ToPrimitive，也不会把 null 与 undefined 视为相等。
        match op {
            StrictEq => return Ok(Self::Scalar(Boolean(self == right))),
            StrictNe => return Ok(Self::Scalar(Boolean(self != right))),
            _ => {}
        }
        let (a, b) = (self.number()?, right.number()?);
        Ok(Self::Scalar(match op {
            Add => Number(a + b),
            Sub => Number(a - b),
            Mul => Number(a * b),
            Div => Number(a / b),
            Rem => Number(a % b),
            BitOr => Number(f64::from(to_i32(a) | to_i32(b))),
            BitAnd => Number(f64::from(to_i32(a) & to_i32(b))),
            Lt => Boolean(a < b),
            Le => Boolean(a <= b),
            Gt => Boolean(a > b),
            Ge => Boolean(a >= b),
            StrictEq | StrictNe => unreachable!(),
        }))
    }

    fn get(self, program: &Program, heap: &[Slot], key: Key) -> Result<Self, Error> {
        match self {
            Self::Object { base, shape } => Ok(program.shapes[shape as usize]
                .iter()
                .position(|&k| k == key)
                .map_or(UNDEFINED, |i| heap[base + i])),
            Self::Scalar(Value::Null | Value::Undefined) => {
                Err(Error::Type("无法读取 null 或 undefined 的属性"))
            }
            Self::Scalar(_) => Err(Error::UnsupportedRuntime("原始值属性访问")),
        }
    }
}

fn to_i32(n: f64) -> i32 {
    if n >= f64::from(i32::MIN) && n <= f64::from(i32::MAX) {
        return n as i32;
    }
    // 先取模再截断，避免 Rust 浮点转整数饱和。无穷取余得 NaN，转为 0。
    (n % 4_294_967_296.0) as i64 as i32
}

struct Frame<'a> {
    function: &'a Function,
    pc: usize,
    base: usize,
}

impl<'a> Frame<'a> {
    fn push(function: &'a Function, stack: &mut Vec<Slot>) -> Result<Self, Error> {
        let base = stack.len();
        let end = base + usize::from(function.registers.max(1));
        if end > STACK_SLOTS {
            return Err(Error::Limit("栈寄存器"));
        }
        stack.resize(end, UNDEFINED);
        Ok(Self {
            function,
            pc: 0,
            base,
        })
    }
}

pub(crate) fn run(program: &Program, limits: Limits<'_>) -> Result<Value, Error> {
    let mut stack = Vec::new();
    let mut callers = Vec::new();
    let mut heap = Vec::new();
    let mut frame = Frame::push(&program.functions[0], &mut stack)?;
    let mut left = limits.instructions;
    loop {
        if (limits.instructions - left).is_multiple_of(256)
            && limits
                .interrupt
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Err(Error::Interrupted);
        }
        left = left.checked_sub(1).ok_or(Error::Limit("指令数"))?;
        let op = frame.function.code[frame.pc];
        frame.pc += 1;
        let reg = |r: Reg| frame.base + usize::from(r);
        match op {
            Op::Load(dst, i) => {
                stack[reg(dst)] = Slot::Scalar(frame.function.constants[i as usize])
            }
            Op::Copy(dst, src) => stack[reg(dst)] = stack[reg(src)],
            Op::Unary(dst, op, src) => stack[reg(dst)] = stack[reg(src)].unary(op)?,
            Op::Binary(dst, op, a, b) => {
                stack[reg(dst)] = stack[reg(a)].binary(op, stack[reg(b)])?;
            }
            Op::Jump(target) => frame.pc = target as usize,
            Op::JumpIfFalse(cond, target) => {
                if !stack[reg(cond)].truthy() {
                    frame.pc = target as usize;
                }
            }
            Op::Call {
                dst,
                function,
                first,
                argc,
            } => {
                if callers.len() >= limits.call_depth {
                    return Err(Error::Limit("调用深度"));
                }
                let callee = &program.functions[function as usize];
                let next = Frame::push(callee, &mut stack)?;
                // 新帧已填充 undefined，仅复制提供的形参，不覆盖调用者实参。
                let count = usize::from(argc.min(callee.params));
                if count != 0 {
                    stack.copy_within(reg(first)..reg(first) + count, next.base);
                }
                let output = reg(dst);
                callers.push((frame, output));
                frame = next;
            }
            Op::Return(src) => {
                let value = stack[reg(src)];
                let Some((parent, output)) = callers.pop() else {
                    return match value {
                        Slot::Scalar(v) => Ok(v),
                        Slot::Object { .. } => Err(Error::UnsupportedRuntime("返回对象给宿主")),
                    };
                };
                stack.truncate(frame.base);
                frame = parent;
                stack[output] = value;
            }
            Op::Object { dst, shape, first } => {
                let count = program.shapes[shape as usize].len();
                let fields = &stack[reg(first)..reg(first) + count];
                stack[reg(dst)] = Slot::object(shape, fields, &mut heap, limits.heap_slots)?;
            }
            Op::Get { dst, object, key } => {
                stack[reg(dst)] = stack[reg(object)].get(program, &heap, key)?;
            }
        }
    }
}
