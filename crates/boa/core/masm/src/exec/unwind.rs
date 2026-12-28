//! Platform unwind metadata encoding and Windows x86-64 dynamic function table registration.

use crate::aarch64::{mov_imm64_insn_count, try_encode_add_sub_imm};

use super::ExecError;

const MAX_FRAME_BYTES: u32 = 0x7FFF_FFF0;
const PROLOGUE_BASE_SIZE: u8 = 4;
const PROLOGUE_SUB_IMM8_SIZE: u8 = 4;
const PROLOGUE_SUB_IMM32_SIZE: u8 = 7;

/// Rounds a requested fixed stack frame size up to a 16-byte boundary.
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned `imm32` displacement (`0x7FFF_FFF0`).
#[must_use]
pub(crate) const fn align_frame_bytes(frame_bytes: u32) -> u32 {
    assert!(
        frame_bytes <= MAX_FRAME_BYTES,
        "frame_bytes exceeds maximum 16-byte-aligned imm32 stack frame"
    );
    let rem = frame_bytes % 16;
    if rem == 0 {
        frame_bytes
    } else {
        frame_bytes + (16 - rem)
    }
}

/// Returns the exact machine-code byte length of a standard x86-64 fixed frame-pointer prologue
/// (`push rbp; mov rbp, rsp; [sub rsp, align16(frame_bytes)]`).
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned `imm32` displacement.
#[must_use]
pub const fn fixed_prologue_size(frame_bytes: u32) -> u8 {
    let alloc = align_frame_bytes(frame_bytes);
    if alloc == 0 {
        PROLOGUE_BASE_SIZE
    } else if alloc <= i8::MAX as u32 {
        PROLOGUE_BASE_SIZE + PROLOGUE_SUB_IMM8_SIZE
    } else {
        PROLOGUE_BASE_SIZE + PROLOGUE_SUB_IMM32_SIZE
    }
}

/// Returns the exact machine-code byte length of a standard `AArch64` fixed frame-pointer prologue
/// (`stp x29, x30, [sp, #-16]!; mov x29, sp; [sub sp, sp, #align16(frame_bytes)]`).
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned frame size.
#[must_use]
pub const fn aarch64_fixed_prologue_size(frame_bytes: u32) -> u8 {
    let alloc = align_frame_bytes(frame_bytes);
    let base: usize = 8;
    let extra = if alloc == 0 {
        0
    } else if try_encode_add_sub_imm(alloc).is_some() {
        4
    } else {
        mov_imm64_insn_count(alloc as u64) * 4 + 4
    };
    #[allow(clippy::cast_possible_truncation)]
    {
        (base + extra) as u8
    }
}

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const UNWIND_VERSION_1: u8 = 1;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const UWOP_PUSH_NONVOL: u8 = 0;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const UWOP_ALLOC_LARGE: u8 = 1;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const UWOP_ALLOC_SMALL: u8 = 2;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const UWOP_SET_FPREG: u8 = 3;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const REG_RBP: u8 = 5;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const PROLOGUE_PUSH_RBP_END: u8 = 1;
const PROLOGUE_SET_FPREG_END: u8 = 4;
const A64_PROLOGUE_FP_LR_SIZE: u8 = 8;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const MAX_SMALL_ALLOC: u32 = 128;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const MAX_SCALED_LARGE_ALLOC: u32 = (u16::MAX as u32) * 8;
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const RUNTIME_FUNCTION_SIZE: usize = 12;

/// Unwind descriptor for a function using a fixed frame-pointer prologue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnwindSpec {
    /// Total byte length of the target fixed frame-pointer prologue.
    pub prologue_size: u8,
    /// Fixed stack allocation in bytes made by the prologue.
    pub stack_alloc: u32,
    /// Whether the prologue saves the frame pointer (`RBP` on x86-64, `X29`/`X30` on `AArch64`).
    pub saved_rbp: bool,
}

impl UnwindSpec {
    /// Builds the [`UnwindSpec`] matching the host architecture's fixed prologue.
    ///
    /// # Panics
    ///
    /// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned frame size.
    #[must_use]
    pub const fn for_fixed_prologue(frame_bytes: u32) -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self::for_aarch64_fixed_prologue(frame_bytes)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self::for_x64_fixed_prologue(frame_bytes)
        }
    }

    /// Builds the [`UnwindSpec`] matching a standard x86-64 fixed frame-pointer prologue
    /// for a requested `frame_bytes` stack frame.
    ///
    /// # Panics
    ///
    /// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned `imm32` displacement.
    #[must_use]
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    pub(crate) const fn for_x64_fixed_prologue(frame_bytes: u32) -> Self {
        Self {
            prologue_size: fixed_prologue_size(frame_bytes),
            stack_alloc: align_frame_bytes(frame_bytes),
            saved_rbp: true,
        }
    }

    /// Builds the [`UnwindSpec`] matching a standard `AArch64` fixed frame-pointer prologue
    /// for a requested `frame_bytes` stack frame.
    ///
    /// # Panics
    ///
    /// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned frame size.
    #[must_use]
    pub const fn for_aarch64_fixed_prologue(frame_bytes: u32) -> Self {
        Self {
            prologue_size: aarch64_fixed_prologue_size(frame_bytes),
            stack_alloc: align_frame_bytes(frame_bytes),
            saved_rbp: true,
        }
    }

    /// Validates this descriptor against the host architecture's fixed-prologue rules.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnwindRegisterFailed`] if the descriptor violates the host
    /// target's alignment or prologue-length invariants.
    pub const fn validate(self) -> Result<(), ExecError> {
        #[cfg(target_arch = "aarch64")]
        {
            self.validate_aarch64()
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            self.validate_x64()
        }
    }

    /// Validates that this descriptor can be encoded as a legal Microsoft x64 `UNWIND_INFO`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnwindRegisterFailed`] if `stack_alloc` is not 8-byte aligned or
    /// `prologue_size` is inconsistent with `saved_rbp` and `stack_alloc`.
    #[cfg_attr(target_arch = "aarch64", allow(dead_code))]
    pub(crate) const fn validate_x64(self) -> Result<(), ExecError> {
        if !self.stack_alloc.is_multiple_of(8)
            || (self.saved_rbp && self.prologue_size < PROLOGUE_SET_FPREG_END)
            || (self.stack_alloc > 0 && self.prologue_size == 0)
            || (self.saved_rbp
                && self.stack_alloc > 0
                && self.prologue_size <= PROLOGUE_SET_FPREG_END)
        {
            return Err(ExecError::UnwindRegisterFailed);
        }
        Ok(())
    }

    /// Validates that this descriptor matches a legal `AArch64` fixed frame-pointer prologue.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::UnwindRegisterFailed`] if `stack_alloc` is not 16-byte aligned,
    /// `prologue_size` is not 4-byte instruction-aligned, or `prologue_size` is too short for
    /// `saved_rbp` and `stack_alloc`.
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    pub(crate) const fn validate_aarch64(self) -> Result<(), ExecError> {
        if !self.stack_alloc.is_multiple_of(16)
            || !self.prologue_size.is_multiple_of(4)
            || (self.saved_rbp && self.prologue_size < A64_PROLOGUE_FP_LR_SIZE)
            || (self.stack_alloc > 0 && self.prologue_size == 0)
            || (self.saved_rbp
                && self.stack_alloc > 0
                && self.prologue_size <= A64_PROLOGUE_FP_LR_SIZE)
        {
            return Err(ExecError::UnwindRegisterFailed);
        }
        Ok(())
    }
}

/// Encodes `spec` into a 4-byte-aligned Microsoft x64 `UNWIND_INFO` byte vector.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
pub(crate) fn encode_unwind_info(spec: UnwindSpec) -> Result<Vec<u8>, ExecError> {
    spec.validate_x64()?;

    let mut codes = Vec::with_capacity(6);
    if spec.stack_alloc > 0 {
        push_alloc_codes(&mut codes, spec.prologue_size, spec.stack_alloc);
    }
    if spec.saved_rbp {
        codes.push(pack_code(PROLOGUE_SET_FPREG_END, UWOP_SET_FPREG, 0));
        codes.push(pack_code(PROLOGUE_PUSH_RBP_END, UWOP_PUSH_NONVOL, REG_RBP));
    }

    let count = u8::try_from(codes.len()).map_err(|_| ExecError::UnwindRegisterFailed)?;
    let frame_reg = if spec.saved_rbp { REG_RBP } else { 0 };
    let padded_slots = codes.len() + usize::from(!codes.len().is_multiple_of(2));

    let mut out = Vec::with_capacity(4 + padded_slots * 2);
    out.extend_from_slice(&[UNWIND_VERSION_1, spec.prologue_size, count, frame_reg]);
    for slot in &codes {
        out.extend_from_slice(&slot.to_le_bytes());
    }
    if !codes.len().is_multiple_of(2) {
        out.extend_from_slice(&0_u16.to_le_bytes());
    }
    Ok(out)
}

/// Appends 4-byte padding, `UNWIND_INFO`, and a trailing `RUNTIME_FUNCTION` entry after `code`.
#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
pub(crate) fn build_unwind_image(
    code: &[u8],
    spec: UnwindSpec,
) -> Result<(Vec<u8>, usize), ExecError> {
    let end_rva = u32::try_from(code.len()).map_err(|_| ExecError::UnwindRegisterFailed)?;
    let unwind_info = encode_unwind_info(spec)?;
    let unwind_off = code
        .len()
        .checked_next_multiple_of(4)
        .ok_or(ExecError::UnwindRegisterFailed)?;
    let unwind_rva = u32::try_from(unwind_off).map_err(|_| ExecError::UnwindRegisterFailed)?;
    let rt_fn_off = unwind_off
        .checked_add(unwind_info.len())
        .ok_or(ExecError::UnwindRegisterFailed)?;
    let total_len = rt_fn_off
        .checked_add(RUNTIME_FUNCTION_SIZE)
        .ok_or(ExecError::UnwindRegisterFailed)?;
    let _ = u32::try_from(total_len).map_err(|_| ExecError::UnwindRegisterFailed)?;

    let mut image = Vec::with_capacity(total_len);
    image.extend_from_slice(code);
    image.resize(unwind_off, 0);
    image.extend_from_slice(&unwind_info);
    image.extend_from_slice(&0_u32.to_le_bytes());
    image.extend_from_slice(&end_rva.to_le_bytes());
    image.extend_from_slice(&unwind_rva.to_le_bytes());
    Ok((image, rt_fn_off))
}

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
const fn pack_code(code_offset: u8, unwind_op: u8, op_info: u8) -> u16 {
    u16::from_le_bytes([code_offset, (op_info << 4) | (unwind_op & 0x0F)])
}

#[cfg(any(test, all(target_os = "windows", target_arch = "x86_64")))]
fn push_alloc_codes(codes: &mut Vec<u16>, code_offset: u8, stack_alloc: u32) {
    if stack_alloc <= MAX_SMALL_ALLOC {
        #[allow(clippy::cast_possible_truncation)]
        let op_info = ((stack_alloc / 8) - 1) as u8;
        codes.push(pack_code(code_offset, UWOP_ALLOC_SMALL, op_info));
    } else if stack_alloc <= MAX_SCALED_LARGE_ALLOC {
        codes.push(pack_code(code_offset, UWOP_ALLOC_LARGE, 0));
        #[allow(clippy::cast_possible_truncation)]
        codes.push((stack_alloc / 8) as u16);
    } else {
        codes.push(pack_code(code_offset, UWOP_ALLOC_LARGE, 1));
        #[allow(clippy::cast_possible_truncation)]
        codes.push((stack_alloc & 0xFFFF) as u16);
        #[allow(clippy::cast_possible_truncation)]
        codes.push((stack_alloc >> 16) as u16);
    }
}

/// Windows x64 `RUNTIME_FUNCTION` entry (`BeginAddress`, `EndAddress`, `UnwindInfoAddress`).
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[repr(C)]
struct RuntimeFunction {
    begin: u32,
    end: u32,
    unwind_info: u32,
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlAddFunctionTable(
        function_table: *mut RuntimeFunction,
        entry_count: u32,
        base_address: u64,
    ) -> u8;
    fn RtlDeleteFunctionTable(function_table: *mut RuntimeFunction) -> u8;
}

/// Active Windows x86-64 dynamic function table registration owned by an [`ExecRegion`](super::ExecRegion).
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub(super) struct UnwindRegistration {
    table: *mut RuntimeFunction,
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
impl UnwindRegistration {
    pub(super) fn register(
        base: *const u8,
        mapped_len: usize,
        rt_fn_offset: usize,
    ) -> Result<Self, ExecError> {
        let end = rt_fn_offset
            .checked_add(size_of::<RuntimeFunction>())
            .ok_or(ExecError::UnwindRegisterFailed)?;
        let align = align_of::<RuntimeFunction>();
        if end > mapped_len
            || !rt_fn_offset.is_multiple_of(align)
            || !base.addr().is_multiple_of(align)
        {
            return Err(ExecError::UnwindRegisterFailed);
        }

        // SAFETY: `base` is page-aligned and both `base.addr()` and `rt_fn_offset` are verified
        // multiples of `align_of::<RuntimeFunction>()`, with `end <= mapped_len`, pointing to
        // the initialized `RUNTIME_FUNCTION` written by `build_unwind_image`.
        #[allow(clippy::cast_ptr_alignment)]
        let table = unsafe { base.add(rt_fn_offset) }
            .cast::<RuntimeFunction>()
            .cast_mut();

        // SAFETY: `table` points to a valid 1-entry `RUNTIME_FUNCTION` backed by the RX pages
        // owned by `ExecRegion`. `ExecRegion::drop` calls `unregister()` before releasing pages.
        if unsafe { RtlAddFunctionTable(table, 1, base as u64) } == 0 {
            return Err(ExecError::UnwindRegisterFailed);
        }
        Ok(Self { table })
    }

    pub(super) fn unregister(self) {
        // SAFETY: `self.table` was registered via `RtlAddFunctionTable`, remains mapped while
        // `ExecRegion::drop` runs, and moving `self` guarantees single unregistration.
        let _ = unsafe { RtlDeleteFunctionTable(self.table) };
    }
}
