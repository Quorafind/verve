//! Portable macro-assembler framework, native instruction encoders, and executable
//! memory management for Boa JIT v2.
//!
//! This crate provides:
//! - the architecture-independent [`Assembler`] buffer, typed [`Label`] allocation,
//!   and forward/backward branch fixup patching;
//! - target instruction encoders ([`x64`] and [`aarch64`]);
//! - the portable [`macro_asm::MacroAssembler`] trait and architecture backends;
//! - [`exec`], the sole module permitted to use `unsafe` code, providing W^X
//!   executable code pages, memory budgets, and platform unwind registration.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![cfg_attr(not(test), deny(unsafe_code))]

use core::fmt;
use core::marker::PhantomData;
use std::error::Error;

pub mod aarch64;
#[allow(unsafe_code)]
pub mod exec;
pub mod macro_asm;
pub mod x64;

/// Opaque handle to a code position within an [`Assembler`].
///
/// Labels are created via [`Assembler::new_label`], referenced by branch instructions,
/// and anchored to a byte offset via [`Assembler::bind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Label(u32);

impl Label {
    /// Returns the raw zero-based index of this label.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Target architecture register and condition code types.
pub trait Arch {
    /// General-purpose integer register type.
    type Gpr: Copy + Eq + fmt::Debug;
    /// Floating-point / SIMD register type.
    type Fpr: Copy + Eq + fmt::Debug;
    /// Branch and conditional-operation predicate type.
    type Cond: Copy + Eq + fmt::Debug;
}

/// Errors produced while binding labels or finalizing emitted machine code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsmError {
    /// A label was allocated (and possibly referenced) but never bound before [`Assembler::finish`].
    UnboundLabel(Label),
    /// [`Assembler::bind`] was called more than once for the same label.
    DuplicateBind(Label),
    /// A relative branch displacement or buffer offset exceeded the target encoding range.
    DispOutOfRange,
}

impl fmt::Display for AsmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnboundLabel(label) => write!(f, "unbound label #{}", label.0),
            Self::DuplicateBind(label) => write!(f, "label #{} bound more than once", label.0),
            Self::DispOutOfRange => write!(f, "relative branch displacement out of range"),
        }
    }
}

impl Error for AsmError {}

/// Encoding kind of a deferred branch or PC-relative fixup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixupKind {
    /// x86-64 PC-relative signed 32-bit displacement (`target - (patch_offset + 4)`).
    Rel32,
    /// `AArch64` `B`/`BL` signed 26-bit instruction offset (`±128 MiB`, 4-byte aligned, bits `[25:0]`).
    Arm64B26,
    /// `AArch64` `B.cond`/`CBZ`/`CBNZ` signed 19-bit instruction offset (`±1 MiB`, 4-byte aligned, bits `[23:5]`).
    Arm64Cond19,
    /// `AArch64` `TBZ`/`TBNZ` signed 14-bit instruction offset (`±32 KiB`, 4-byte aligned, bits `[18:5]`).
    Arm64Test14,
    /// `AArch64` `ADR` signed 21-bit byte offset (`±1 MiB`, `immlo[30:29] | immhi[23:5]`).
    Arm64Adr21,
}

/// Deferred relocation site waiting for its target [`Label`] to be bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fixup {
    offset: usize,
    kind: FixupKind,
}

/// Resolution state of a single [`Label`].
#[derive(Debug, Clone)]
enum LabelState {
    Unbound(Vec<Fixup>),
    Bound(usize),
}

/// Architecture-parameterized byte buffer and label backpatching engine.
pub struct Assembler<A: Arch> {
    buf: Vec<u8>,
    labels: Vec<LabelState>,
    pending_error: Option<AsmError>,
    _arch: PhantomData<A>,
}

impl<A: Arch> fmt::Debug for Assembler<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Assembler")
            .field("len", &self.buf.len())
            .field("labels", &self.labels.len())
            .field("pending_error", &self.pending_error)
            .finish()
    }
}

impl<A: Arch> Default for Assembler<A> {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Arch> Assembler<A> {
    /// Creates an empty assembler buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buf: Vec::new(),
            labels: Vec::new(),
            pending_error: None,
            _arch: PhantomData,
        }
    }

    /// Creates an empty assembler buffer with pre-allocated byte capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
            labels: Vec::new(),
            pending_error: None,
            _arch: PhantomData,
        }
    }

    /// Returns the bytes emitted so far.
    #[must_use]
    pub fn buf(&self) -> &[u8] {
        &self.buf
    }

    /// Returns the current byte offset in the code buffer.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.buf.len()
    }

    /// Returns the bound byte offset of `label`, or `None` if unbound or invalid.
    #[must_use]
    pub fn label_offset(&self, label: Label) -> Option<usize> {
        match self.labels.get(label.index()) {
            Some(LabelState::Bound(off)) => Some(*off),
            _ => None,
        }
    }

    /// Appends a raw little-endian `i32` (for inline jump tables placed after code).
    pub fn emit_raw_i32(&mut self, value: i32) {
        self.emit_i32(value);
    }

    /// Allocates a new unbound [`Label`].
    ///
    /// # Panics
    ///
    /// Panics if more than `u32::MAX` labels are allocated in a single assembler.
    #[must_use]
    pub fn new_label(&mut self) -> Label {
        let id = u32::try_from(self.labels.len()).expect("label count exceeds u32::MAX");
        self.labels.push(LabelState::Unbound(Vec::new()));
        Label(id)
    }

    /// Binds `label` to the current buffer offset and patches all recorded forward references.
    ///
    /// # Errors
    ///
    /// Returns [`AsmError::DuplicateBind`] if `label` was already bound,
    /// [`AsmError::UnboundLabel`] if `label` does not belong to this assembler, or
    /// [`AsmError::DispOutOfRange`] if any forward reference cannot reach the target offset.
    pub fn bind(&mut self, label: Label) -> Result<(), AsmError> {
        let target = self.offset();
        let Some(slot) = self.labels.get_mut(label.index()) else {
            return Err(AsmError::UnboundLabel(label));
        };
        if matches!(slot, LabelState::Bound(_)) {
            return Err(AsmError::DuplicateBind(label));
        }
        let prev = core::mem::replace(slot, LabelState::Bound(target));
        let LabelState::Unbound(fixups) = prev else {
            return Err(AsmError::DuplicateBind(label));
        };
        for fixup in fixups {
            self.apply_fixup(fixup, target)?;
        }
        Ok(())
    }

    /// Validates that every allocated label has been bound and returns the final machine code.
    ///
    /// # Errors
    ///
    /// Returns any deferred displacement error recorded during emission, or
    /// [`AsmError::UnboundLabel`] for the first label that was never bound.
    pub fn finish(self) -> Result<Vec<u8>, AsmError> {
        if let Some(err) = self.pending_error {
            return Err(err);
        }
        for (id, state) in (0_u32..).zip(&self.labels) {
            if matches!(state, LabelState::Unbound(_)) {
                return Err(AsmError::UnboundLabel(Label(id)));
            }
        }
        Ok(self.buf)
    }

    pub(crate) fn emit_u8(&mut self, byte: u8) {
        self.buf.push(byte);
    }

    pub(crate) fn emit_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn emit_u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn emit_i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn emit_slice(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Emits a 32-bit PC-relative displacement to `label`, either immediately (backward branch)
    /// or as a zero placeholder with a recorded fixup (forward branch).
    pub(crate) fn emit_rel32(&mut self, label: Label) {
        let patch_offset = self.offset();
        match self.labels.get_mut(label.index()) {
            Some(LabelState::Bound(target)) => {
                let target = *target;
                match compute_rel32(target, patch_offset) {
                    Ok(disp) => self.emit_i32(disp),
                    Err(err) => {
                        self.pending_error.get_or_insert(err);
                        self.emit_i32(0);
                    }
                }
            }
            Some(LabelState::Unbound(fixups)) => {
                fixups.push(Fixup {
                    offset: patch_offset,
                    kind: FixupKind::Rel32,
                });
                self.emit_i32(0);
            }
            None => {
                self.pending_error
                    .get_or_insert(AsmError::UnboundLabel(label));
                self.emit_i32(0);
            }
        }
    }

    /// Emits a 32-bit `AArch64` instruction with a PC-relative fixup targeting `label`.
    pub(crate) fn emit_a64_branch(&mut self, base_insn: u32, label: Label, kind: FixupKind) {
        let patch_offset = self.offset();
        match self.labels.get_mut(label.index()) {
            Some(LabelState::Bound(target)) => {
                let target = *target;
                match encode_a64_fixup(base_insn, target, patch_offset, kind) {
                    Ok(patched) => self.emit_u32(patched),
                    Err(err) => {
                        self.pending_error.get_or_insert(err);
                        self.emit_u32(base_insn);
                    }
                }
            }
            Some(LabelState::Unbound(fixups)) => {
                fixups.push(Fixup {
                    offset: patch_offset,
                    kind,
                });
                self.emit_u32(base_insn);
            }
            None => {
                self.pending_error
                    .get_or_insert(AsmError::UnboundLabel(label));
                self.emit_u32(base_insn);
            }
        }
    }

    fn apply_fixup(&mut self, fixup: Fixup, target: usize) -> Result<(), AsmError> {
        let end = fixup
            .offset
            .checked_add(4)
            .ok_or(AsmError::DispOutOfRange)?;
        let slice = self
            .buf
            .get_mut(fixup.offset..end)
            .ok_or(AsmError::DispOutOfRange)?;
        match fixup.kind {
            FixupKind::Rel32 => {
                let disp = compute_rel32(target, fixup.offset)?;
                slice.copy_from_slice(&disp.to_le_bytes());
                Ok(())
            }
            kind @ (FixupKind::Arm64B26
            | FixupKind::Arm64Cond19
            | FixupKind::Arm64Test14
            | FixupKind::Arm64Adr21) => {
                let mut raw = [0_u8; 4];
                raw.copy_from_slice(slice);
                let insn = u32::from_le_bytes(raw);
                let patched = encode_a64_fixup(insn, target, fixup.offset, kind)?;
                slice.copy_from_slice(&patched.to_le_bytes());
                Ok(())
            }
        }
    }
}

fn compute_rel32(target: usize, patch_offset: usize) -> Result<i32, AsmError> {
    let next_ip = patch_offset
        .checked_add(4)
        .ok_or(AsmError::DispOutOfRange)?;
    let target_i = i128::try_from(target).map_err(|_| AsmError::DispOutOfRange)?;
    let next_i = i128::try_from(next_ip).map_err(|_| AsmError::DispOutOfRange)?;
    i32::try_from(target_i - next_i).map_err(|_| AsmError::DispOutOfRange)
}

fn signed_field(value: i128, bits: u32) -> Result<u32, AsmError> {
    let min = -(1_i128 << (bits - 1));
    let max = (1_i128 << (bits - 1)) - 1;
    if value < min || value > max {
        return Err(AsmError::DispOutOfRange);
    }
    let mask = (1_u32 << bits) - 1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok((value as u32) & mask)
}

fn encode_a64_fixup(
    insn: u32,
    target: usize,
    patch_offset: usize,
    kind: FixupKind,
) -> Result<u32, AsmError> {
    let target_i = i128::try_from(target).map_err(|_| AsmError::DispOutOfRange)?;
    let pc_i = i128::try_from(patch_offset).map_err(|_| AsmError::DispOutOfRange)?;
    let delta = target_i - pc_i;
    match kind {
        FixupKind::Arm64B26 => {
            if (delta & 3) != 0 {
                return Err(AsmError::DispOutOfRange);
            }
            let imm26 = signed_field(delta >> 2, 26)?;
            Ok(insn | imm26)
        }
        FixupKind::Arm64Cond19 => {
            if (delta & 3) != 0 {
                return Err(AsmError::DispOutOfRange);
            }
            let imm19 = signed_field(delta >> 2, 19)?;
            Ok(insn | (imm19 << 5))
        }
        FixupKind::Arm64Test14 => {
            if (delta & 3) != 0 {
                return Err(AsmError::DispOutOfRange);
            }
            let imm14 = signed_field(delta >> 2, 14)?;
            Ok(insn | (imm14 << 5))
        }
        FixupKind::Arm64Adr21 => {
            let raw = signed_field(delta, 21)?;
            let immlo = raw & 0b11;
            let immhi = (raw >> 2) & 0x0007_FFFF;
            Ok(insn | (immlo << 29) | (immhi << 5))
        }
        FixupKind::Rel32 => Err(AsmError::DispOutOfRange),
    }
}
