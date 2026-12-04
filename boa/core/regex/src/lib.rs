//! ECMAScript regular expression compiler, backtracking VM (R1), and x86-64 JIT (R2).

#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod char_class;
mod compiler;
mod flags;
mod ir;
mod jit;
mod parser;
#[cfg(test)]
mod tests;
#[allow(unsafe_code)]
#[path = "jit/trampoline.rs"]
mod trampoline;
mod vm;

pub use char_class::CharClass;
use core::fmt;
pub use flags::Flags;
pub use ir::{ClassId, GroupId, Inst, LookaroundKind, MarkId, Pc, Prefilter, SubProgramId};
pub use jit::JitRegex;
pub use vm::{CompiledRegex, DEFAULT_MAX_STEPS, Match};

/// Errors produced while compiling or executing a regular expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegexError {
    /// Syntax error in the pattern or flags at the given byte offset.
    Syntax {
        /// Byte offset where the error occurred.
        pos: usize,
        /// Static error message.
        message: &'static str,
    },
    /// Valid ECMAScript feature not yet supported.
    Unsupported(&'static str),
    /// Pattern exceeded nesting, capture, or bytecode limits.
    TooComplex,
    /// Execution exceeded the configured backtracking step budget.
    StepLimitExceeded,
}
impl RegexError {
    pub(crate) const fn syntax(pos: usize, message: &'static str) -> Self {
        Self::Syntax { pos, message }
    }
}
impl fmt::Display for RegexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { pos, message } => {
                write!(f, "regex syntax error at byte {pos}: {message}")
            }
            Self::Unsupported(feat) => write!(f, "unsupported regex feature: {feat}"),
            Self::TooComplex => f.write_str("regex pattern is too complex"),
            Self::StepLimitExceeded => f.write_str("regex execution step limit exceeded"),
        }
    }
}
impl std::error::Error for RegexError {}
