use boa_jit_abi::{RuntimeFn, ValueTag};

use crate::aarch64::Gpr as A64Gpr;
use crate::exec::UnwindSpec;
use crate::x64::{Gpr, X64};
use crate::{AsmError, Assembler};

use super::{
    AArch64MacroAssembler, AArch64Regs, BaseMem, BlindingMode, MacroAssembler, TagCond,
    X64MacroAssembler, X64Regs, aarch64_fixed_prologue_size, align_frame_bytes,
    fixed_prologue_size,
};

/// Architecture-independent NaN-boxed `int32` addition template using only [`MacroAssembler`].
///
/// Signature of the emitted function:
/// `extern "C" fn(jcx: *mut JitContext, lhs: u64, rhs: u64) -> u64`.
///
/// Fast path checks that both operands carry [`ValueTag::Int32`], adds them with overflow
/// detection, and re-boxes the result; non-`Int32` operands or signed overflow branch to the
/// slow path calling [`RuntimeFn::AddGeneric`].
pub(crate) fn emit_add_boxed<M: MacroAssembler>(m: &mut M) -> Result<(), AsmError> {
    let regs = M::REGS;
    let fp = regs.fp;
    let jcx = regs.jcx;
    let acc = regs.acc;
    let s0 = regs.scratch[0];
    let s1 = regs.scratch[1];
    let arg0 = regs.args[0];
    let arg1 = regs.args[1];
    let arg2 = regs.args[2];

    let saved_jcx = BaseMem::disp(fp, -8);
    let saved_lhs = BaseMem::disp(fp, -16);
    let saved_rhs = BaseMem::disp(fp, -24);
    let slow = m.new_label();

    m.emit_fixed_prologue(32);
    m.store64(saved_jcx, jcx);
    m.move_reg(jcx, arg0);
    m.store64(saved_lhs, arg1);
    m.store64(saved_rhs, arg2);

    m.branch_tag(arg1, ValueTag::Int32, TagCond::NotEqual, s0, slow);
    m.branch_tag(arg2, ValueTag::Int32, TagCond::NotEqual, s0, slow);
    m.unbox_int32(acc, arg1);
    m.unbox_int32(s1, arg2);
    m.add32_overflow(acc, acc, s1, slow);
    m.box_int32(acc, acc);

    m.load64(jcx, saved_jcx);
    m.emit_fixed_epilogue(32);

    m.bind(slow)?;
    m.move_reg(arg0, jcx);
    m.load64(arg1, saved_lhs);
    m.load64(arg2, saved_rhs);
    m.call_runtime(jcx, RuntimeFn::AddGeneric, s0);

    m.load64(jcx, saved_jcx);
    m.emit_fixed_epilogue(32);
    Ok(())
}

#[test]
fn generic_emit_add_boxed_monomorphizes() {
    let mut x64_masm = X64MacroAssembler::new();
    emit_add_boxed(&mut x64_masm).unwrap();
    let x64_code = x64_masm.finish().unwrap();
    assert!(!x64_code.is_empty());

    let mut a64_masm = AArch64MacroAssembler::new();
    emit_add_boxed(&mut a64_masm).unwrap();
    let a64_code = a64_masm.finish().unwrap();
    assert!(!a64_code.is_empty());
    assert_eq!(a64_code.len() % 4, 0);
}

#[test]
fn aarch64_blinding_hides_64bit_and_32bit_immediates() {
    let secret64: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let secret32: u32 = 0xCAFE_BABE;
    let key: u64 = 0x1357_9BDF_2468_ACE0;

    let mut blinded = AArch64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
    blinded.load_imm64(AArch64Regs::ACC, secret64);
    blinded.load_imm32(AArch64Regs::S0, secret32);
    blinded.ret();
    let bytes = blinded.finish().unwrap();
    assert_eq!(bytes.len() % 4, 0);
    assert!(!bytes.windows(8).any(|w| w == secret64.to_le_bytes()));
    assert!(!bytes.windows(4).any(|w| w == secret32.to_le_bytes()));

    // Verify none of the raw 16-bit chunks of `secret64` appear as a MOVZ/MOVK imm16 operand.
    #[allow(clippy::cast_possible_truncation)]
    let raw_chunks = [
        secret64 as u16,
        (secret64 >> 16) as u16,
        (secret64 >> 32) as u16,
        (secret64 >> 48) as u16,
    ];
    for word_bytes in bytes.chunks_exact(4) {
        let word = u32::from_le_bytes(word_bytes.try_into().unwrap());
        let imm16 = ((word >> 5) & 0xFFFF) as u16;
        assert!(
            !raw_chunks.contains(&imm16),
            "blinded AArch64 instruction {word:#010x} leaked unmasked imm16 {imm16:#06x}"
        );
    }
}

#[test]
fn blinding_hides_64bit_and_32bit_immediates_in_machine_code() {
    let secret64: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let secret32: u32 = 0xCAFE_BABE;
    let key: u64 = 0x1357_9BDF_2468_ACE0;

    let mut plain = X64MacroAssembler::new();
    plain.load_imm64(X64Regs::ACC, secret64);
    plain.ret();
    let plain_bytes = plain.finish().unwrap();
    assert!(
        plain_bytes.windows(8).any(|w| w == secret64.to_le_bytes()),
        "unblinded code should contain raw 64-bit immediate"
    );

    let mut blinded = X64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
    blinded.load_imm64(X64Regs::ACC, secret64);
    blinded.load_imm32(X64Regs::S0, secret32);
    blinded.ret();
    let blinded_bytes = blinded.finish().unwrap();
    assert!(
        !blinded_bytes
            .windows(8)
            .any(|w| w == secret64.to_le_bytes()),
        "blinded code must not contain raw 64-bit immediate"
    );
    assert!(
        !blinded_bytes
            .windows(4)
            .any(|w| w == secret32.to_le_bytes()),
        "blinded code must not contain raw 32-bit immediate"
    );
}

#[test]
fn fixed_prologue_size_matches_unwind_spec() {
    for frame_bytes in [0_u32, 8, 16, 32, 64, 112, 128, 256, 4096, 8192, 600_000] {
        let mut x64_masm = X64MacroAssembler::new();
        x64_masm.emit_fixed_prologue(frame_bytes);
        let x64_actual = x64_masm.asm().offset();
        let x64_expected = usize::from(fixed_prologue_size(frame_bytes));
        let x64_spec = UnwindSpec::for_x64_fixed_prologue(frame_bytes);

        assert_eq!(
            x64_actual, x64_expected,
            "x64 prologue size mismatch for {frame_bytes}"
        );
        assert_eq!(usize::from(x64_spec.prologue_size), x64_actual);
        assert_eq!(x64_spec.stack_alloc, align_frame_bytes(frame_bytes));
        assert!(x64_spec.saved_rbp);
        assert!(x64_spec.validate_x64().is_ok());

        let mut a64_masm = AArch64MacroAssembler::new();
        a64_masm.emit_fixed_prologue(frame_bytes);
        let a64_actual = a64_masm.asm().offset();
        let a64_expected = usize::from(aarch64_fixed_prologue_size(frame_bytes));
        let a64_spec = UnwindSpec::for_aarch64_fixed_prologue(frame_bytes);

        assert_eq!(
            a64_actual, a64_expected,
            "aarch64 prologue size mismatch for {frame_bytes}"
        );
        assert_eq!(usize::from(a64_spec.prologue_size), a64_actual);
        assert_eq!(a64_spec.stack_alloc, align_frame_bytes(frame_bytes));
        assert!(a64_spec.saved_rbp);
        assert!(a64_spec.validate_aarch64().is_ok());

        assert!(
            UnwindSpec::for_fixed_prologue(frame_bytes)
                .validate()
                .is_ok()
        );
    }
}

#[test]
fn ror_encoding_exact_bytes() {
    let encode = |f: fn(&mut Assembler<X64>)| {
        let mut a = Assembler::<X64>::new();
        f(&mut a);
        a.finish().unwrap()
    };

    assert_eq!(
        encode(|a| a.ror_imm(Gpr::Rax, 32)),
        [0x48, 0xC1, 0xC8, 0x20]
    );
    assert_eq!(
        encode(|a| a.ror_imm(Gpr::R12, 32)),
        [0x49, 0xC1, 0xCC, 0x20]
    );
    assert_eq!(encode(|a| a.ror_imm(Gpr::Rax, 1)), [0x48, 0xD1, 0xC8]);
    assert_eq!(encode(|a| a.ror_cl(Gpr::Rcx)), [0x48, 0xD3, 0xC9]);
    assert_eq!(encode(|a| a.ror32_imm(Gpr::Rdx, 8)), [0xC1, 0xCA, 0x08]);
    assert_eq!(encode(|a| a.ror32_cl(Gpr::R8)), [0x41, 0xD3, 0xC8]);
}

#[test]
fn x64_register_roles_match_platform_abi() {
    let roles = X64MacroAssembler::REGS;
    assert_eq!(roles.fp, Gpr::Rbp);
    assert_eq!(roles.jcx, Gpr::R12);
    assert_eq!(roles.acc, Gpr::Rax);
    assert_eq!(
        X64Regs::WINDOWS_ARGS,
        [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9]
    );
    assert_eq!(X64Regs::SYSV_ARGS, [Gpr::Rdi, Gpr::Rsi, Gpr::Rdx, Gpr::Rcx]);

    #[cfg(windows)]
    assert_eq!(roles.args, X64Regs::WINDOWS_ARGS);
    #[cfg(not(windows))]
    assert_eq!(roles.args, X64Regs::SYSV_ARGS);

    // S0 and S1 must never overlap FP, JCX, ACC, or any C ABI argument register.
    for s in [X64Regs::S0, X64Regs::S1] {
        assert_ne!(s, roles.fp);
        assert_ne!(s, roles.jcx);
        assert_ne!(s, roles.acc);
        assert!(!roles.args.contains(&s));
    }
}

#[test]
fn aarch64_register_roles_and_large_displacements() {
    let roles = AArch64MacroAssembler::REGS;
    assert_eq!(roles.fp, A64Gpr::X29);
    assert_eq!(AArch64Regs::LR, A64Gpr::X30);
    assert_eq!(roles.jcx, A64Gpr::X19);
    assert_eq!(roles.acc, A64Gpr::X0);
    assert_eq!(roles.args, [A64Gpr::X0, A64Gpr::X1, A64Gpr::X2, A64Gpr::X3]);
    assert_eq!(
        roles.scratch,
        [A64Gpr::X9, A64Gpr::X10, A64Gpr::X11, A64Gpr::X12]
    );
    for s in roles.scratch {
        assert_ne!(s, roles.fp);
        assert_ne!(s, AArch64Regs::LR);
        assert_ne!(s, roles.jcx);
        assert_ne!(s, roles.acc);
        assert_ne!(s, A64Gpr::X16);
        assert_ne!(s, A64Gpr::X17);
        assert!(!roles.args.contains(&s));
    }

    // Large and unaligned BaseMem displacements must materialize through X16 cleanly.
    let mut masm = AArch64MacroAssembler::new();
    for disp in [
        i32::MIN,
        -40_000,
        -4096,
        -300,
        -8,
        0,
        3,
        16,
        4096,
        40_000,
        i32::MAX,
    ] {
        masm.load64(AArch64Regs::ACC, BaseMem::disp(AArch64Regs::FP, disp));
        masm.store64(BaseMem::disp(AArch64Regs::FP, disp), AArch64Regs::S0);
        masm.load32(AArch64Regs::S1, BaseMem::disp(A64Gpr::Sp, disp));
        masm.store32(BaseMem::disp(A64Gpr::Sp, disp), AArch64Regs::S2);
    }
    let code = masm.finish().unwrap();
    assert_eq!(code.len() % 4, 0);
}
