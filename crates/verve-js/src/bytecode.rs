use crate::Value;

pub(crate) type Reg = u16;
pub(crate) type Key = u16;

#[derive(Debug, Default)]
pub(crate) struct Function {
    pub code: Vec<Op>,
    pub constants: Vec<Value>,
    pub registers: u16,
    pub params: u16,
}

/// 0 号函数是脚本入口。寄存器编号相对当前帧，跳转目标相对当前函数。
/// 实参和对象字面量的值各自占一段连续寄存器，从 first 开始。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    Load(Reg, u16),
    Copy(Reg, Reg),
    Unary(Reg, Unary, Reg),
    Binary(Reg, Binary, Reg, Reg),
    Jump(u32),
    JumpIfFalse(Reg, u32),
    Call {
        dst: Reg,
        function: u16,
        first: Reg,
        argc: u16,
    },
    Return(Reg),
    Object {
        dst: Reg,
        shape: u16,
        first: Reg,
    },
    Get {
        dst: Reg,
        object: Reg,
        key: Key,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Unary {
    Neg,
    Plus,
    Not,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Binary {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitOr,
    BitAnd,
    Lt,
    Le,
    Gt,
    Ge,
    StrictEq,
    StrictNe,
}
