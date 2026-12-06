//! Linear bytecode IR, typed identifiers, and prefilter metadata for compiled regular expressions.

#![forbid(unsafe_code)]

use crate::{CharClass, Flags};

/// Bytecode instruction program counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Pc(pub u32);
/// Identifier of a compiled [`CharClass`] inside a program's class table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClassId(pub u32);
/// Identifier of a zero-width repetition progress mark slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MarkId(pub u16);
/// One-based capturing group identifier (`1..=capture_count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GroupId(pub u16);
/// Identifier of a compiled lookaround subprogram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubProgramId(pub u32);
/// Kind of lookaround assertion (`(?=...)`, `(?!...)`, `(?<=...)`, `(?<!...)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaroundKind {
    /// Positive lookahead `(?=...)`.
    PositiveLookahead,
    /// Negative lookahead `(?!...)`.
    NegativeLookahead,
    /// Positive lookbehind `(?<=...)`.
    PositiveLookbehind,
    /// Negative lookbehind `(?<!...)`.
    NegativeLookbehind,
}
impl LookaroundKind {
    /// Returns `true` for positive assertions (`(?=...)`, `(?<=...)`).
    #[must_use]
    pub const fn is_positive(self) -> bool {
        matches!(self, Self::PositiveLookahead | Self::PositiveLookbehind)
    }
    /// Returns `true` for lookbehind assertions (`(?<=...)`, `(?<!...)`).
    #[must_use]
    pub const fn is_behind(self) -> bool {
        matches!(self, Self::PositiveLookbehind | Self::NegativeLookbehind)
    }
}
/// Compact linear bytecode instruction executed by the backtracking VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inst {
    /// Match a single exact code unit or code point.
    MatchChar(u32),
    /// Match a single character case-insensitively (canonicalized target).
    MatchCharNoCase(u32),
    /// Match a contiguous literal sequence stored in the literal pool.
    MatchLiteral {
        /// Pool start offset.
        offset: u32,
        /// Literal length in code points.
        len: u32,
        /// Case-insensitive flag.
        ignore_case: bool,
    },
    /// Match any character.
    MatchAny {
        /// Whether `.` matches line terminators.
        dot_all: bool,
    },
    /// Match a character class.
    MatchClass(ClassId),
    /// Greedy single-character loop with a single range backtrack frame.
    RepeatCharGreedy {
        /// Target code point.
        ch: u32,
        /// Minimum repetitions.
        min: u32,
        /// Optional maximum repetitions.
        max: Option<u32>,
        /// Case-insensitive flag.
        ignore_case: bool,
    },
    /// Greedy character-class loop with a single range backtrack frame.
    RepeatClassGreedy {
        /// Character class identifier.
        class: ClassId,
        /// Minimum repetitions.
        min: u32,
        /// Optional maximum repetitions.
        max: Option<u32>,
    },
    /// Greedy dot loop with a single range backtrack frame.
    RepeatAnyGreedy {
        /// Whether `.` matches line terminators.
        dot_all: bool,
        /// Minimum repetitions.
        min: u32,
        /// Optional maximum repetitions.
        max: Option<u32>,
    },
    /// Start-of-input or start-of-line anchor (`^`).
    AnchorStart {
        /// Multiline flag.
        multiline: bool,
    },
    /// End-of-input or end-of-line anchor (`$`).
    AnchorEnd {
        /// Multiline flag.
        multiline: bool,
    },
    /// Word boundary assertion (`\b` / `\B`).
    WordBoundary {
        /// True for `\B`.
        negated: bool,
    },
    /// Push `second` onto the backtrack stack and continue at `first`.
    Split {
        /// Primary branch.
        first: Pc,
        /// Fallback branch.
        second: Pc,
    },
    /// Unconditional jump.
    Jump(Pc),
    /// Record capture group start position.
    SaveStart(GroupId),
    /// Record capture group end position.
    SaveEnd(GroupId),
    /// Reset capture groups `start..=end` before a repetition iteration.
    ClearCaptures {
        /// First group (inclusive).
        start: GroupId,
        /// Last group (inclusive).
        end: GroupId,
    },
    /// Match previously captured text of `group`.
    Backref {
        /// Target 1-based capture group.
        group: GroupId,
        /// Case-insensitive flag.
        ignore_case: bool,
    },
    /// Execute a lookahead or lookbehind subprogram atomically.
    Lookaround {
        /// Polarity and direction.
        kind: LookaroundKind,
        /// Subprogram identifier.
        subprogram: SubProgramId,
    },
    /// Record current position into a progress mark slot.
    SetMark(MarkId),
    /// Fail if position did not advance since `SetMark`.
    CheckProgress(MarkId),
    /// Successful match termination.
    Match,
}
/// Compile-time search prefilter for skipping impossible starting offsets.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Prefilter {
    /// No prefilter available.
    #[default]
    None,
    /// Pattern is anchored at index `0` (non-multiline `^`).
    StartAnchor,
    /// Deterministic case-sensitive UTF-16 literal prefix.
    LiteralPrefix(Vec<u16>),
    /// 128-bit ASCII start-character membership bitmap.
    AsciiStartBitmap([u64; 2]),
    /// Required exact ASCII byte preceded by a greedy ASCII character class
    /// (e.g. `(\w+)@` or `\d{4}-`), enabling fast byte scanning with bounded backward rewind.
    InnerByteAfterClass {
        /// Required exact ASCII byte following the prefix class.
        byte: u8,
        /// 128-bit ASCII membership bitmap for the prefix character class.
        class_bits: [u64; 2],
        /// Minimum repetitions of the prefix class (`>= 1`).
        min_len: u32,
        /// Optional maximum repetitions of the prefix class.
        max_len: Option<u32>,
    },
}
#[derive(Debug, Clone, Default)]
pub(crate) struct Program {
    pub(crate) flags: Flags,
    pub(crate) instructions: Vec<Inst>,
    pub(crate) subprograms: Vec<Vec<Inst>>,
    pub(crate) classes: Vec<CharClass>,
    pub(crate) literals: Vec<u32>,
    pub(crate) capture_count: u16,
    pub(crate) mark_count: u16,
    pub(crate) named_groups: Vec<(String, GroupId)>,
    pub(crate) prefilter: Prefilter,
}
