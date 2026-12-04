//! x86-64 architectural marker, registers, condition codes, and memory operands.

use crate::Arch;

/// Zero-sized architecture marker for x86-64.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct X64;

impl Arch for X64 {
    type Gpr = Gpr;
    type Fpr = Xmm;
    type Cond = Cond;
}

/// x86-64 general-purpose registers (`RAX`..`R15`), indexed by their 4-bit hardware encoding.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Gpr {
    /// Accumulator (`0`).
    Rax = 0,
    /// Counter (`1`).
    Rcx = 1,
    /// Data (`2`).
    Rdx = 2,
    /// Base (`3`).
    Rbx = 3,
    /// Stack pointer (`4`). Cannot be used as an `SIB` index register.
    Rsp = 4,
    /// Base pointer (`5`). Requires an explicit `disp8` when encoded with zero displacement.
    Rbp = 5,
    /// Source index (`6`).
    Rsi = 6,
    /// Destination index (`7`).
    Rdi = 7,
    /// Extended register `r8` (`8`).
    R8 = 8,
    /// Extended register `r9` (`9`).
    R9 = 9,
    /// Extended register `r10` (`10`).
    R10 = 10,
    /// Extended register `r11` (`11`).
    R11 = 11,
    /// Extended register `r12` (`12`). Requires an `SIB` byte when used as memory base.
    R12 = 12,
    /// Extended register `r13` (`13`). Requires an explicit `disp8` when encoded with zero displacement.
    R13 = 13,
    /// Extended register `r14` (`14`).
    R14 = 14,
    /// Extended register `r15` (`15`).
    R15 = 15,
}

impl Gpr {
    /// Returns the 4-bit hardware register number (`0..=15`).
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Returns the low 3 bits used in `ModR/M`, `SIB`, or `+rd` opcode fields.
    #[must_use]
    pub const fn low3(self) -> u8 {
        self.code() & 0b111
    }

    /// Returns `true` if the register is `R8`..`R15` and sets a `REX` extension bit.
    #[must_use]
    pub const fn needs_rex(self) -> bool {
        self.code() >= 8
    }

    /// Returns `true` if addressing the low 8-bit sub-register requires a `REX` prefix
    /// (`spl`, `bpl`, `sil`, `dil`, or `r8b`..`r15b`).
    #[must_use]
    pub const fn needs_rex_for_byte(self) -> bool {
        self.code() >= 4
    }

    /// Returns `true` for `Rsp` and `R12` (low 3 bits `0b100`), which require an `SIB` byte as base.
    #[must_use]
    pub const fn is_rsp_or_r12(self) -> bool {
        self.low3() == 0b100
    }

    /// Returns `true` for `Rbp` and `R13` (low 3 bits `0b101`), which require `mod=01` with `disp8=0`
    /// when used with zero displacement.
    #[must_use]
    pub const fn is_rbp_or_r13(self) -> bool {
        self.low3() == 0b101
    }
}

/// x86-64 `SSE2` scalar/packed floating-point registers (`XMM0`..`XMM15`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Xmm {
    /// `xmm0` (`0`).
    Xmm0 = 0,
    /// `xmm1` (`1`).
    Xmm1 = 1,
    /// `xmm2` (`2`).
    Xmm2 = 2,
    /// `xmm3` (`3`).
    Xmm3 = 3,
    /// `xmm4` (`4`).
    Xmm4 = 4,
    /// `xmm5` (`5`).
    Xmm5 = 5,
    /// `xmm6` (`6`).
    Xmm6 = 6,
    /// `xmm7` (`7`).
    Xmm7 = 7,
    /// `xmm8` (`8`).
    Xmm8 = 8,
    /// `xmm9` (`9`).
    Xmm9 = 9,
    /// `xmm10` (`10`).
    Xmm10 = 10,
    /// `xmm11` (`11`).
    Xmm11 = 11,
    /// `xmm12` (`12`).
    Xmm12 = 12,
    /// `xmm13` (`13`).
    Xmm13 = 13,
    /// `xmm14` (`14`).
    Xmm14 = 14,
    /// `xmm15` (`15`).
    Xmm15 = 15,
}

impl Xmm {
    /// Returns the 4-bit hardware register number (`0..=15`).
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Returns the low 3 bits used in `ModR/M` fields.
    #[must_use]
    pub const fn low3(self) -> u8 {
        self.code() & 0b111
    }

    /// Returns `true` if the register is `Xmm8`..`Xmm15` and sets a `REX` extension bit.
    #[must_use]
    pub const fn needs_rex(self) -> bool {
        self.code() >= 8
    }
}

/// Standard 4-bit x86-64 condition codes (`cc` field in `Jcc`, `CMOVcc`, `SETcc`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cond {
    /// Overflow (`OF == 1`).
    O = 0x0,
    /// Not overflow (`OF == 0`).
    No = 0x1,
    /// Below / carry (`CF == 1`, unsigned `<`).
    B = 0x2,
    /// Above or equal / not carry (`CF == 0`, unsigned `>=`).
    Ae = 0x3,
    /// Equal / zero (`ZF == 1`).
    E = 0x4,
    /// Not equal / not zero (`ZF == 0`).
    Ne = 0x5,
    /// Below or equal (`CF == 1 || ZF == 1`, unsigned `<=`).
    Be = 0x6,
    /// Above (`CF == 0 && ZF == 0`, unsigned `>`).
    A = 0x7,
    /// Sign (`SF == 1`).
    S = 0x8,
    /// Not sign (`SF == 0`).
    Ns = 0x9,
    /// Parity / parity even (`PF == 1`).
    P = 0xA,
    /// Not parity / parity odd (`PF == 0`).
    Np = 0xB,
    /// Less (`SF != OF`, signed `<`).
    L = 0xC,
    /// Greater or equal (`SF == OF`, signed `>=`).
    Ge = 0xD,
    /// Less or equal (`ZF == 1 || SF != OF`, signed `<=`).
    Le = 0xE,
    /// Greater (`ZF == 0 && SF == OF`, signed `>`).
    G = 0xF,
}

impl Cond {
    /// Returns the 4-bit condition code value (`0x0..=0xF`).
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Returns the logical negation of this condition code (`code ^ 1`).
    #[must_use]
    pub const fn invert(self) -> Self {
        match self {
            Self::O => Self::No,
            Self::No => Self::O,
            Self::B => Self::Ae,
            Self::Ae => Self::B,
            Self::E => Self::Ne,
            Self::Ne => Self::E,
            Self::Be => Self::A,
            Self::A => Self::Be,
            Self::S => Self::Ns,
            Self::Ns => Self::S,
            Self::P => Self::Np,
            Self::Np => Self::P,
            Self::L => Self::Ge,
            Self::Ge => Self::L,
            Self::Le => Self::G,
            Self::G => Self::Le,
        }
    }
}

/// Index register scale factor in an x86-64 `SIB` byte.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scale {
    /// Multiply index by 1 (`ss = 0b00`).
    X1 = 0,
    /// Multiply index by 2 (`ss = 0b01`).
    X2 = 1,
    /// Multiply index by 4 (`ss = 0b10`).
    X4 = 2,
    /// Multiply index by 8 (`ss = 0b11`).
    X8 = 3,
}

impl Scale {
    /// Returns the 2-bit `SIB` scale field (`0..=3`).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self as u8
    }
}

/// Effective address operand `[base + index * scale + disp]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mem {
    base: Gpr,
    index: Option<(Gpr, Scale)>,
    disp: i32,
}

impl Mem {
    /// Creates an indirect memory operand `[base]` with zero displacement.
    #[must_use]
    pub const fn base(base: Gpr) -> Self {
        Self {
            base,
            index: None,
            disp: 0,
        }
    }

    /// Creates a base-plus-displacement memory operand `[base + disp]`.
    #[must_use]
    pub const fn disp(base: Gpr, disp: i32) -> Self {
        Self {
            base,
            index: None,
            disp,
        }
    }

    /// Creates a scaled-index memory operand `[base + index * scale + disp]`.
    ///
    /// # Panics
    ///
    /// Panics if `index` is [`Gpr::Rsp`], which x86-64 `SIB` encoding reserves to mean
    /// "no index register". (`Gpr::R12` is valid because `REX.X = 1` distinguishes it.)
    #[must_use]
    pub const fn indexed(base: Gpr, index: Gpr, scale: Scale, disp: i32) -> Self {
        assert!(
            !matches!(index, Gpr::Rsp),
            "RSP cannot be encoded as an x86-64 SIB index register"
        );
        Self {
            base,
            index: Some((index, scale)),
            disp,
        }
    }

    /// Fallible counterpart to [`Mem::indexed`] that returns `None` when `index` is [`Gpr::Rsp`].
    #[must_use]
    pub const fn try_indexed(base: Gpr, index: Gpr, scale: Scale, disp: i32) -> Option<Self> {
        if matches!(index, Gpr::Rsp) {
            None
        } else {
            Some(Self {
                base,
                index: Some((index, scale)),
                disp,
            })
        }
    }

    /// Returns the base register.
    #[must_use]
    pub const fn base_reg(self) -> Gpr {
        self.base
    }

    /// Returns the optional `(index, scale)` pair.
    #[must_use]
    pub const fn index_reg(self) -> Option<(Gpr, Scale)> {
        self.index
    }

    /// Returns the signed 32-bit displacement.
    #[must_use]
    pub const fn displacement(self) -> i32 {
        self.disp
    }

    pub(super) const fn rex_x(self) -> bool {
        match self.index {
            Some((idx, _)) => idx.needs_rex(),
            None => false,
        }
    }

    pub(super) const fn rex_b(self) -> bool {
        self.base.needs_rex()
    }
}
