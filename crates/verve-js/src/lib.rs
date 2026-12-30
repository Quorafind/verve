//! Verve 的独立 JS 子集实验。仅用于可信的小型脚本，尚未接入页面。
//! 编译产物不持有 Oxc 的分配器或运行态对象，可在全新状态下重复执行。

mod bytecode;
mod compiler;
mod vm;

use std::fmt;
use std::sync::atomic::AtomicBool;

use bytecode::{Function, Key};

/// 原型限于小型源码。函数、键和实参数都受此上界约束，可用 u16 索引。
pub const MAX_SOURCE_BYTES: usize = 16 * 1024;

/// 只有标量能离开一次执行。内部的对象引用随执行结束失效。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Syntax(String),
    Unsupported { offset: u32, feature: &'static str },
    UnsupportedRuntime(&'static str),
    Type(&'static str),
    Limit(&'static str),
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "SyntaxError: {message}"),
            Self::Unsupported { offset, feature } => {
                write!(f, "源码字节 {offset} 处尚不支持{feature}")
            }
            Self::UnsupportedRuntime(feature) => write!(f, "运行时尚不支持{feature}"),
            Self::Type(message) => write!(f, "TypeError: {message}"),
            Self::Limit(resource) => write!(f, "超出{resource}限制"),
            Self::Interrupted => f.write_str("执行已中断"),
        }
    }
}

impl std::error::Error for Error {}

/// 所有 JS 调用共享同一组预算。interrupt 由宿主设置，VM 只负责读取。
#[derive(Clone, Copy, Debug)]
pub struct Limits<'a> {
    /// 单次执行所有调用合计可执行的字节码条数。
    pub instructions: u64,
    /// 同时活动的函数调用数，脚本入口不计入。
    pub call_depth: usize,
    /// 本次执行累计分配的属性值槽，空对象也占一槽。
    pub heap_slots: usize,
    /// 进入 VM 及随后每 256 条指令检查一次。编译期不检查。
    pub interrupt: Option<&'a AtomicBool>,
}

impl Default for Limits<'_> {
    fn default() -> Self {
        Self {
            instructions: 100_000_000,
            call_depth: 256,
            heap_slots: 262_144,
            interrupt: None,
        }
    }
}

#[derive(Debug)]
pub struct Program {
    functions: Vec<Function>,
    shapes: Vec<Vec<Key>>,
}

impl Program {
    /// 编译经典脚本。先检查整棵语法树，再允许执行。
    pub fn compile(source: &str) -> Result<Self, Error> {
        compiler::compile(source)
    }

    /// 以新的寄存器、调用栈和对象区执行同一份只读字节码。
    pub fn run(&self, limits: Limits<'_>) -> Result<Value, Error> {
        vm::run(self, limits)
    }
}
