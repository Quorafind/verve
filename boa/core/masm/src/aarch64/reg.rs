//! `AArch64` architectural marker, registers, condition codes, shifts, and memory operands.

use crate::Arch;

/// Zero-sized architecture marker for `AArch64` (ARMv8-A A64).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AArch64;

impl Arch for AArch64 {
    type Gpr = Gpr;
    type Fpr = Fpr;
    type Cond = Cond;
}

/// `AArch64` general-purpose integer registers (`X0`..`X30`), distinguishing [`Gpr::Sp`]
/// from [`Gpr::Xzr`] so encoding never silently confuses register 31.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Gpr {
    /// Argument / result register `x0` (`0`).
    X0 = 0,
    /// Argument / result register `x1` (`1`).
    X1 = 1,
    /// Argument register `x2` (`2`).
    X2 = 2,
    /// Argument register `x3` (`3`).
    X3 = 3,
    /// Argument register `x4` (`4`).
    X4 = 4,
    /// Argument register `x5` (`5`).
    X5 = 5,
    /// Argument register `x6` (`6`).
    X6 = 6,
    /// Argument register `x7` (`7`).
    X7 = 7,
    /// Indirect result location register `x8` (`8`).
    X8 = 8,
    /// Caller-saved temporary `x9` (`9`).
    X9 = 9,
    /// Caller-saved temporary `x10` (`10`).
    X10 = 10,
    /// Caller-saved temporary `x11` (`11`).
    X11 = 11,
    /// Caller-saved temporary `x12` (`12`).
    X12 = 12,
    /// Caller-saved temporary `x13` (`13`).
    X13 = 13,
    /// Caller-saved temporary `x14` (`14`).
    X14 = 14,
    /// Caller-saved temporary `x15` (`15`).
    X15 = 15,
    /// Intra-procedure-call scratch register `x16` / `ip0` (`16`).
    X16 = 16,
    /// Intra-procedure-call scratch register `x17` / `ip1` (`17`).
    X17 = 17,
    /// Platform register `x18` (`18`, reserved on Darwin/Windows).
    X18 = 18,
    /// Callee-saved register `x19` (`19`).
    X19 = 19,
    /// Callee-saved register `x20` (`20`).
    X20 = 20,
    /// Callee-saved register `x21` (`21`).
    X21 = 21,
    /// Callee-saved register `x22` (`22`).
    X22 = 22,
    /// Callee-saved register `x23` (`23`).
    X23 = 23,
    /// Callee-saved register `x24` (`24`).
    X24 = 24,
    /// Callee-saved register `x25` (`25`).
    X25 = 25,
    /// Callee-saved register `x26` (`26`).
    X26 = 26,
    /// Callee-saved register `x27` (`27`).
    X27 = 27,
    /// Callee-saved register `x28` (`28`).
    X28 = 28,
    /// Frame pointer `x29` / `fp` (`29`).
    X29 = 29,
    /// Link register `x30` / `lr` (`30`).
    X30 = 30,
    /// Stack pointer `sp` (hardware encoding `31` in SP-accepting operand positions).
    Sp = 31,
    /// Zero register `xzr` / `wzr` (hardware encoding `31` in ZR-accepting operand positions).
    Xzr = 32,
}

impl Gpr {
    /// Frame pointer alias (`x29`).
    pub const FP: Self = Self::X29;
    /// Link register alias (`x30`).
    pub const LR: Self = Self::X30;
    /// First intra-procedure-call scratch register (`x16`).
    pub const IP0: Self = Self::X16;
    /// Second intra-procedure-call scratch register (`x17`).
    pub const IP1: Self = Self::X17;

    /// Returns `true` if this register is the stack pointer [`Gpr::Sp`].
    #[must_use]
    pub const fn is_sp(self) -> bool {
        matches!(self, Self::Sp)
    }

    /// Returns `true` if this register is the zero register [`Gpr::Xzr`].
    #[must_use]
    pub const fn is_zr(self) -> bool {
        matches!(self, Self::Xzr)
    }

    /// Returns the 5-bit hardware encoding (`0..=31`) for an operand position where `31` means `XZR`/`WZR`.
    ///
    /// # Panics
    ///
    /// Panics if `self` is [`Gpr::Sp`].
    #[must_use]
    pub const fn code_zr(self) -> u32 {
        assert!(
            !matches!(self, Self::Sp),
            "SP cannot be encoded in an XZR/WZR operand position"
        );
        if matches!(self, Self::Xzr) {
            31
        } else {
            self as u32
        }
    }

    /// Returns the 5-bit hardware encoding (`0..=31`) for an operand position where `31` means `SP`.
    ///
    /// # Panics
    ///
    /// Panics if `self` is [`Gpr::Xzr`].
    #[must_use]
    pub const fn code_sp(self) -> u32 {
        assert!(
            !matches!(self, Self::Xzr),
            "XZR cannot be encoded in an SP operand position"
        );
        self as u32
    }

    /// Returns the raw 5-bit hardware encoding (`0..=31`), mapping both `Sp` and `Xzr` to `31`.
    #[must_use]
    pub const fn raw_code(self) -> u32 {
        if matches!(self, Self::Xzr) {
            31
        } else {
            self as u32
        }
    }
}

/// `AArch64` scalar double-precision floating-point registers (`D0`..`D31`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fpr {
    /// `d0` (`0`).
    D0 = 0,
    /// `d1` (`1`).
    D1 = 1,
    /// `d2` (`2`).
    D2 = 2,
    /// `d3` (`3`).
    D3 = 3,
    /// `d4` (`4`).
    D4 = 4,
    /// `d5` (`5`).
    D5 = 5,
    /// `d6` (`6`).
    D6 = 6,
    /// `d7` (`7`).
    D7 = 7,
    /// `d8` (`8`).
    D8 = 8,
    /// `d9` (`9`).
    D9 = 9,
    /// `d10` (`10`).
    D10 = 10,
    /// `d11` (`11`).
    D11 = 11,
    /// `d12` (`12`).
    D12 = 12,
    /// `d13` (`13`).
    D13 = 13,
    /// `d14` (`14`).
    D14 = 14,
    /// `d15` (`15`).
    D15 = 15,
    /// `d16` (`16`).
    D16 = 16,
    /// `d17` (`17`).
    D17 = 17,
    /// `d18` (`18`).
    D18 = 18,
    /// `d19` (`19`).
    D19 = 19,
    /// `d20` (`20`).
    D20 = 20,
    /// `d21` (`21`).
    D21 = 21,
    /// `d22` (`22`).
    D22 = 22,
    /// `d23` (`23`).
    D23 = 23,
    /// `d24` (`24`).
    D24 = 24,
    /// `d25` (`25`).
    D25 = 25,
    /// `d26` (`26`).
    D26 = 26,
    /// `d27` (`27`).
    D27 = 27,
    /// `d28` (`28`).
    D28 = 28,
    /// `d29` (`29`).
    D29 = 29,
    /// `d30` (`30`).
    D30 = 30,
    /// `d31` (`31`).
    D31 = 31,
}

impl Fpr {
    /// Returns the 5-bit hardware register number (`0..=31`).
    #[must_use]
    pub const fn code(self) -> u32 {
        self as u32
    }
}

/// Standard 4-bit `AArch64` condition codes (`cond` field in `B.cond`, `CSEL`, `CSINC`, `CSET`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cond {
    /// Equal (`Z == 1`).
    Eq = 0x0,
    /// Not equal (`Z == 0`).
    Ne = 0x1,
    /// Carry set / unsigned higher or same (`C == 1`, alias `HS`).
    Cs = 0x2,
    /// Carry clear / unsigned lower (`C == 0`, alias `LO`).
    Cc = 0x3,
    /// Minus / negative (`N == 1`).
    Mi = 0x4,
    /// Plus / positive or zero (`N == 0`).
    Pl = 0x5,
    /// Signed overflow (`V == 1`).
    Vs = 0x6,
    /// No signed overflow (`V == 0`).
    Vc = 0x7,
    /// Unsigned higher (`C == 1 && Z == 0`).
    Hi = 0x8,
    /// Unsigned lower or same (`!(C == 1 && Z == 0)`).
    Ls = 0x9,
    /// Signed greater than or equal (`N == V`).
    Ge = 0xA,
    /// Signed less than (`N != V`).
    Lt = 0xB,
    /// Signed greater than (`Z == 0 && N == V`).
    Gt = 0xC,
    /// Signed less than or equal (`!(Z == 0 && N == V)`).
    Le = 0xD,
    /// Always (`0xE`).
    Al = 0xE,
    /// Always / reserved (`0xF`).
    Nv = 0xF,
}

impl Cond {
    /// Unsigned higher or same alias for [`Cond::Cs`].
    pub const HS: Self = Self::Cs;
    /// Unsigned lower alias for [`Cond::Cc`].
    pub const LO: Self = Self::Cc;

    /// Returns the 4-bit condition code (`0x0..=0xF`).
    #[must_use]
    pub const fn code(self) -> u32 {
        self as u32
    }

    /// Returns the condition code with bit 0 flipped (`code ^ 1`), which logically negates
    /// all conditional predicates [`Cond::Eq`]..=[`Cond::Le`].
    #[must_use]
    pub const fn invert(self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::Cs => Self::Cc,
            Self::Cc => Self::Cs,
            Self::Mi => Self::Pl,
            Self::Pl => Self::Mi,
            Self::Vs => Self::Vc,
            Self::Vc => Self::Vs,
            Self::Hi => Self::Ls,
            Self::Ls => Self::Hi,
            Self::Ge => Self::Lt,
            Self::Lt => Self::Ge,
            Self::Gt => Self::Le,
            Self::Le => Self::Gt,
            Self::Al => Self::Nv,
            Self::Nv => Self::Al,
        }
    }
}

/// Shift operation applied to the second register operand in shifted-register ALU instructions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShiftKind {
    /// Logical shift left (`0b00`).
    Lsl = 0b00,
    /// Logical shift right (`0b01`).
    Lsr = 0b01,
    /// Arithmetic shift right (`0b10`).
    Asr = 0b10,
    /// Rotate right (`0b11`; legal only in logical instructions, not `ADD`/`SUB`).
    Ror = 0b11,
}

impl ShiftKind {
    /// Returns the 2-bit shift field (`0..=3`).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self as u32
    }
}

/// Register shift operand `(kind, amount)` for `AArch64` shifted-register instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Shift {
    /// Shift kind (`LSL`, `LSR`, `ASR`, or `ROR`).
    pub kind: ShiftKind,
    /// Shift amount (`0..64` for 64-bit, `0..32` for 32-bit).
    pub amount: u8,
}

impl Shift {
    /// No shift (`LSL #0`).
    pub const NONE: Self = Self::lsl(0);

    /// Logical shift left by `amount` bits.
    #[must_use]
    pub const fn lsl(amount: u8) -> Self {
        Self {
            kind: ShiftKind::Lsl,
            amount,
        }
    }

    /// Logical shift right by `amount` bits.
    #[must_use]
    pub const fn lsr(amount: u8) -> Self {
        Self {
            kind: ShiftKind::Lsr,
            amount,
        }
    }

    /// Arithmetic shift right by `amount` bits.
    #[must_use]
    pub const fn asr(amount: u8) -> Self {
        Self {
            kind: ShiftKind::Asr,
            amount,
        }
    }

    /// Rotate right by `amount` bits (valid for logical shifted-register instructions).
    #[must_use]
    pub const fn ror(amount: u8) -> Self {
        Self {
            kind: ShiftKind::Ror,
            amount,
        }
    }
}

/// Operand extension mode for `ADD`/`SUB (extended register)` instructions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Extend {
    /// Unsigned extend byte (`UXTB`, `0b000`).
    Uxtb = 0b000,
    /// Unsigned extend halfword (`UXTH`, `0b001`).
    Uxth = 0b001,
    /// Unsigned extend word (`UXTW`, `0b010`).
    Uxtw = 0b010,
    /// Unsigned extend doubleword / `LSL` (`UXTX`, `0b011`).
    Uxtx = 0b011,
    /// Signed extend byte (`SXTB`, `0b100`).
    Sxtb = 0b100,
    /// Signed extend halfword (`SXTH`, `0b101`).
    Sxth = 0b101,
    /// Signed extend word (`SXTW`, `0b110`).
    Sxtw = 0b110,
    /// Signed extend doubleword (`SXTX`, `0b111`).
    Sxtx = 0b111,
}

impl Extend {
    /// Returns the 3-bit `option` field (`0..=7`).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self as u32
    }
}

/// Index register extension mode for `AArch64` register-offset load/store instructions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexExtend {
    /// Zero-extend 32-bit index register (`UXTW`, `0b010`).
    Uxtw = 0b010,
    /// 64-bit index register with optional element scaling (`LSL`, `0b011`).
    Lsl = 0b011,
    /// Sign-extend 32-bit index register (`SXTW`, `0b110`).
    Sxtw = 0b110,
    /// 64-bit signed index register (`SXTX`, `0b111`).
    Sxtx = 0b111,
}

impl IndexExtend {
    /// Returns the 3-bit `option` field (`0b010`, `0b011`, `0b110`, or `0b111`).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self as u32
    }
}

/// `AArch64` memory operand for scalar load and store instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mem {
    /// Base plus byte offset `[base, #offset]`.
    ///
    /// Uses scaled 12-bit unsigned offset (`LDR`/`STR`) when `offset >= 0`, aligned to the
    /// access size, and within `imm12 << size`; otherwise falls back to signed 9-bit unscaled
    /// offset (`LDUR`/`STUR`, `-256..=255`).
    Offset {
        /// Base register (`X0`..`X30` or [`Gpr::Sp`]).
        base: Gpr,
        /// Byte offset from `base`.
        offset: i32,
    },
    /// Base plus optionally extended and element-scaled index `[base, index, extend {#scale}]`.
    RegIndex {
        /// Base register (`X0`..`X30` or [`Gpr::Sp`]).
        base: Gpr,
        /// Index register (`X0`..`X30` or [`Gpr::Xzr`]).
        index: Gpr,
        /// Extension mode applied to `index`.
        extend: IndexExtend,
        /// When `true`, scales `index` by the access size (`lsl #log2(size)`).
        scaled: bool,
    },
}

impl Mem {
    /// Creates an indirect memory operand `[base]` with zero offset.
    #[must_use]
    pub const fn base(base: Gpr) -> Self {
        Self::Offset { base, offset: 0 }
    }

    /// Creates a base-plus-displacement memory operand `[base, #offset]`.
    #[must_use]
    pub const fn disp(base: Gpr, offset: i32) -> Self {
        Self::Offset { base, offset }
    }

    /// Creates a 64-bit register-indexed memory operand `[base, index]` or `[base, index, lsl #scale]`.
    #[must_use]
    pub const fn indexed(base: Gpr, index: Gpr, scaled: bool) -> Self {
        Self::RegIndex {
            base,
            index,
            extend: IndexExtend::Lsl,
            scaled,
        }
    }

    /// Creates an extended register-indexed memory operand `[base, index, extend {#scale}]`.
    #[must_use]
    pub const fn indexed_ext(base: Gpr, index: Gpr, extend: IndexExtend, scaled: bool) -> Self {
        Self::RegIndex {
            base,
            index,
            extend,
            scaled,
        }
    }
}

/// Addressing mode for `AArch64` `STP` / `LDP` load/store pair instructions.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PairMode {
    /// Post-indexed `[base], #imm` (`0b001`).
    PostIndex = 0b001,
    /// Signed offset `[base, #imm]` (`0b010`).
    Offset = 0b010,
    /// Pre-indexed `[base, #imm]!` (`0b011`).
    PreIndex = 0b011,
}

impl PairMode {
    /// Returns the 3-bit addressing mode field (`bits [25:23]`).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self as u32
    }
}
